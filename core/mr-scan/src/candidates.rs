//! Candidatos de volumen (INV-03 §8.7 y §8.8, SC-04): hipótesis por anclaje, votación por
//! geometría exacta, atribución de corridas, enlaces comprobados, indicadores, confianza por reglas
//! y puntuación que solo ordena.
//!
//! **Hipótesis** `(inicio, clúster, tamaño de registro)`, sin tolerancia (otra geometría es otro
//! candidato):
//! - sector de arranque en `p`: principal `inicio = p`; copia `inicio = p − total × S` y la variante
//!   `p − (total + 1) × S`;
//! - registro 0 de `$MFT` (anclaje `a`) cuyo `$DATA` empieza en el VCN 0 del LCN `l0` y declara un
//!   tamaño asignado de `k` clústeres exactos: `c = asignado / k` (potencia de dos entre 512 B y
//!   2 MiB) e `inicio = a − l0 × c`.
//!
//! **Atribución**: los fragmentos de la MFT salen de los runs del registro 0 del propio candidato
//! (o, sin él, del LCN de `$MFT` del arranque); el fragmento `i` espera el anclaje
//! `inicio + (LCN_i − VCN_i) × c` y los números de registro que caben en él. Las corridas con ese
//! anclaje son **propias**; las de otro anclaje cuyos registros caen dentro de la extensión de la
//! MFT esperada cuentan como enlaces de posición incorrectos.
//!
//! **Enlaces comprobados** (lecturas acotadas y deterministas, muestreo por paso fijo): posición
//! (cada registro propio dice ser el número que le corresponde por su posición), padre (el
//! `$FILE_NAME` de un registro en uso cita un directorio en uso con la misma secuencia) e índice (un
//! `INDX` está donde dicen los runs de `$INDEX_ALLOCATION` de su directorio). Un sector no fiable
//! nunca cuenta ni a favor ni en contra: el enlace no se comprueba.
//!
//! **Confianza** (reglas de `docs/formatos/escaneo.md`): `Valid` con al menos 64 enlaces, coherencia
//! ≥ 95 % y principal más copia o dos referencias independientes de distinta clase (arranque,
//! registro 0, `$MFTMirr`); no se presentan los candidatos de una sola referencia sin enlaces
//! correctos, los de coherencia < 50 % y los de una sola referencia cuyas corridas ya explica un
//! candidato mejor puntuado con dos o más referencias; el resto, `Suspicious` con sus motivos.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use mr_common::Confidence;
use mr_fs_ntfs::attr::{types, AttrBody};
use mr_fs_ntfs::boot::MAX_CLUSTER_SIZE;
use mr_fs_ntfs::index::I30;
use mr_fs_ntfs::record::FileRecord;
use mr_fs_ntfs::runs::decode_runs;
use mr_fs_ntfs::values::FileName;
use mr_io::resilient::{read_sectors_mapped, OnError, ReadPolicy};
use mr_io::BlockDevice;
use mr_part::search::Check;
use mr_store::rusqlite::{params, Connection};
use mr_store::Store;

use crate::db::{self, Area, MetaRow};
use crate::ntfs::{BootHit, IndxHit};
use crate::plan::Coverage;
use crate::runs::{Run, RunKind};
use crate::Result;

/// Enlaces comprobados por candidato y clase, por defecto y como máximo.
pub const DEFAULT_MAX_LINKS: u64 = 4096;
pub const LIMIT_MAX_LINKS: u64 = 65536;
/// Reglas de confianza (INV-03 §8.8; umbrales provisionales, ADR-032).
pub const MIN_LINKS_VALID: u64 = 64;
pub const VALID_COHERENCE_PPM: u64 = 950_000;
pub const HIDE_COHERENCE_PPM: u64 = 500_000;
/// Grupos de hipótesis evaluados como mucho (los demás se descartan por orden de inicio).
pub const MAX_GROUPS: usize = 4096;
/// Registros leídos en caché durante la verificación.
const CACHE_RECORDS: usize = 4096;

/// Opciones del cálculo de candidatos.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CandidateOptions {
    /// Enlaces de padre y de índice comprobados como mucho por candidato (cada uno).
    pub max_links: u64,
}

impl Default for CandidateOptions {
    fn default() -> Self {
        Self {
            max_links: DEFAULT_MAX_LINKS,
        }
    }
}

/// Indicadores de un candidato con los símbolos de la búsqueda exprés (`+ x ? o -`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Indicators {
    /// `P`: sector de arranque principal en el inicio.
    pub primary: Check,
    /// `C`: copia del arranque al final.
    pub backup: Check,
    /// `M`: MFT en la posición esperada.
    pub mft: Check,
    /// `m`: `$MFTMirr` en la posición esperada.
    pub mirror: Check,
    /// `R`: directorio raíz (registro 5) en uso.
    pub root: Check,
    /// `G`: geometría deducida de la MFT sin sector de arranque.
    pub geometry: Check,
}

fn symbol_check(c: char) -> Option<Check> {
    Some(match c {
        '+' => Check::Yes,
        'x' => Check::No,
        '?' => Check::Unverifiable,
        'o' => Check::Outside,
        '-' => Check::NotApplicable,
        _ => return None,
    })
}

impl Indicators {
    /// Forma compacta: `P+ C+ M+ m+ R+ G-`.
    pub fn text(&self) -> String {
        [
            ('P', self.primary),
            ('C', self.backup),
            ('M', self.mft),
            ('m', self.mirror),
            ('R', self.root),
            ('G', self.geometry),
        ]
        .iter()
        .map(|(l, c)| format!("{l}{}", c.symbol()))
        .collect::<Vec<_>>()
        .join(" ")
    }

    pub fn parse(s: &str) -> Option<Self> {
        let v: Vec<Check> = s
            .split(' ')
            .map(|t| t.chars().nth(1).and_then(symbol_check))
            .collect::<Option<_>>()?;
        match v.as_slice() {
            [p, c, m, mm, r, g] => Some(Indicators {
                primary: *p,
                backup: *c,
                mft: *m,
                mirror: *mm,
                root: *r,
                geometry: *g,
            }),
            _ => None,
        }
    }

    fn plus(&self) -> u64 {
        [self.primary, self.backup, self.mft, self.mirror, self.root]
            .iter()
            .filter(|c| **c == Check::Yes)
            .count() as u64
    }
}

/// Enlaces correctos y comprobados de una clase (`position`, `parent`, `index`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkCount {
    pub kind: String,
    pub correct: u64,
    pub checked: u64,
}

/// Candidato de volumen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    /// Posición en la lista presentada (desde 1).
    pub ordinal: u32,
    pub fs: String,
    /// Número de serie del arranque (sin arranque, `None`).
    pub serial: Option<u64>,
    /// Inicio en bytes del origen (negativo si empieza antes de la imagen).
    pub start_byte: i64,
    pub size_bytes: u64,
    /// El tamaño no sale de un arranque (cota de `$Bitmap` o de lo atribuido).
    pub size_estimated: bool,
    pub sector_size: u32,
    pub cluster_size: u32,
    pub record_size: u32,
    /// Anclaje del primer fragmento de la MFT (posición del registro 0).
    pub mft_anchor: i64,
    /// Candidato principal del que es versión (mismo número de serie, otra geometría).
    pub version_of: Option<u32>,
    pub confidence: Confidence,
    /// Solo ordena dentro de cada confianza.
    pub score: u64,
    pub indicators: Indicators,
    pub links: Vec<LinkCount>,
    /// Bytes de los registros propios (cota inferior del espacio usado).
    pub min_used_bytes: u64,
    /// Fracción del rango del candidato ya escaneada, en partes por millón.
    pub coverage_ppm: u32,
    pub own_records: u64,
    pub damaged_records: u64,
    /// Clases de referencia independientes que confirman la geometría (`boot`, `record0`,
    /// `mirror`).
    pub references: Vec<String>,
}

impl Candidate {
    pub fn is_valid(&self) -> bool {
        self.confidence == Confidence::Valid
    }

    pub fn links_correct(&self) -> u64 {
        self.links.iter().map(|l| l.correct).sum()
    }

    pub fn links_checked(&self) -> u64 {
        self.links.iter().map(|l| l.checked).sum()
    }

    /// Coherencia (enlaces correctos / comprobados) en partes por millón.
    pub fn coherence_ppm(&self) -> Option<u64> {
        let c = self.links_checked();
        (c > 0).then(|| self.links_correct() * 1_000_000 / c)
    }

    /// Motivos de la confianza sospechosa (códigos estables).
    pub fn reasons(&self) -> Vec<String> {
        match &self.confidence {
            Confidence::Suspicious(r) => r.clone(),
            _ => Vec::new(),
        }
    }
}

/// Fragmento de la MFT esperado.
#[derive(Debug, Clone, Copy)]
struct Frag {
    anchor: i64,
    lo: u64,
    hi: u64,
    /// Extensión en bytes del origen, si se conoce la longitud.
    extent: Option<(i64, i64)>,
}

#[derive(Default)]
struct Group {
    primary: Vec<BootHit>,
    backup: Vec<BootHit>,
    rec0: Vec<MetaRow>,
}

/// Contexto de evaluación.
struct Ctx<'a> {
    conn: &'a Connection,
    job: i64,
    dev: &'a dyn BlockDevice,
    area: &'a Area,
    cov: &'a Coverage,
    unreliable: Vec<(u64, u64)>,
    max_links: u64,
    policy: ReadPolicy,
}

/// Evaluación de un grupo antes de ordenar y presentar.
struct Eval {
    cand: Candidate,
    hidden: bool,
    /// Corridas que explica (propias y de `$MFTMirr`): `(tamaño, anclaje, primer número)`.
    used: BTreeSet<(u32, i64, u64)>,
    own_keys: BTreeSet<(u32, i64, u64)>,
}

fn pow2_cluster(c: u64) -> bool {
    c.is_power_of_two() && (512..=MAX_CLUSTER_SIZE).contains(&c)
}

fn mul(a: u64, b: u64) -> Option<i64> {
    i64::try_from(i128::from(a) * i128::from(b)).ok()
}

/// Calcula los candidatos con lo que hay en la base, los guarda (sustituyendo los anteriores) y
/// los devuelve en el orden presentado.
pub(crate) fn compute(
    store: &mut Store,
    job: i64,
    dev: &dyn BlockDevice,
    area: &Area,
    cov: &Coverage,
    opts: &CandidateOptions,
) -> Result<Vec<Candidate>> {
    let max_links = opts.max_links.clamp(1, LIMIT_MAX_LINKS);
    let cands = {
        let conn = store.connection();
        let unreliable = db::unreliable(conn, job)?
            .into_iter()
            .map(|(l, n, _)| (l, n))
            .collect();
        let ctx = Ctx {
            conn,
            job,
            dev,
            area,
            cov,
            unreliable,
            max_links,
            policy: ReadPolicy {
                retries: area.retries,
                on_error: OnError::FillAndContinue,
                ..ReadPolicy::default()
            },
        };
        build(&ctx)?
    };
    let tx = store.immediate()?;
    save(&tx, job, &cands)?;
    tx.commit()?;
    Ok(cands)
}

fn build(ctx: &Ctx<'_>) -> Result<Vec<Candidate>> {
    let mut groups: BTreeMap<(i64, u32, u32), Group> = BTreeMap::new();
    for b in db::load_boots(ctx.conn, ctx.job)? {
        let p = b.pos as i64;
        groups
            .entry((p, b.cluster_size, b.record_size))
            .or_default()
            .primary
            .push(b.clone());
        for d in [b.total_sectors, b.total_sectors + 1] {
            if let Some(off) = mul(d, u64::from(b.bps)) {
                groups
                    .entry((p - off, b.cluster_size, b.record_size))
                    .or_default()
                    .backup
                    .push(b.clone());
            }
        }
    }
    for m in db::load_meta(ctx.conn, ctx.job, Some(0))? {
        let Some(d) = &m.data else { continue };
        let Some(first) = d.runs.first() else {
            continue;
        };
        let (Some(l0), true) = (first.lcn, d.start_vcn == 0 && first.vcn == 0) else {
            continue;
        };
        let k = d.last_vcn.wrapping_add(1);
        if k == 0 || !d.allocated.is_multiple_of(k) || !pow2_cluster(d.allocated / k) {
            continue;
        }
        let c = d.allocated / k;
        let Some(off) = mul(l0, c) else { continue };
        groups
            .entry((m.anchor - off, c as u32, m.record_size))
            .or_default()
            .rec0
            .push(m);
    }
    let mut evals = Vec::new();
    for ((start, c, rs), g) in groups.into_iter().take(MAX_GROUPS) {
        if let Some(e) = evaluate(ctx, start, c, rs, &g)? {
            evals.push(e);
        }
    }
    Ok(present(evals))
}

impl Ctx<'_> {
    /// Indicador de una estructura ausente en `[pos, pos + len)`: fuera del origen, no verificable
    /// (sector no fiable o aún sin escanear) o ausente.
    fn absent(&self, pos: i64, len: u64) -> Check {
        let size = self.dev.size();
        if pos < 0 || (pos as u64).saturating_add(len) > size {
            return Check::Outside;
        }
        let p = pos as u64;
        let ss = u64::from(self.dev.sector_size());
        let (l0, l1) = (p / ss, (p + len).div_ceil(ss));
        let k = self.unreliable.partition_point(|&(l, _)| l < l1);
        if k > 0 {
            let (l, n) = self.unreliable[k - 1];
            if l + n > l0 {
                return Check::Unverifiable;
            }
        }
        if p < self.area.start_byte || p >= self.area.end_byte {
            return Check::Unverifiable;
        }
        if !self
            .cov
            .get((p - self.area.start_byte) / self.area.chunk_bytes)
        {
            return Check::Unverifiable;
        }
        Check::No
    }

    /// Lee `len` bytes en `pos` con la lectura tolerante: `None` si cae fuera o algún sector no es
    /// fiable.
    fn read(&self, pos: i64, len: usize) -> Option<Vec<u8>> {
        if pos < 0 {
            return None;
        }
        let p = pos as u64;
        let ss = u64::from(self.dev.sector_size());
        let end = p.checked_add(len as u64)?;
        if end > self.dev.sector_count() * ss {
            return None;
        }
        let (l0, l1) = (p / ss, end.div_ceil(ss));
        let (data, states) = read_sectors_mapped(self.dev, l0, l1 - l0, &self.policy).ok()?;
        if !states.iter().all(|s| s.is_trustworthy()) {
            return None;
        }
        let o = (p - l0 * ss) as usize;
        Some(data[o..o + len].to_vec())
    }

    /// Fracción escaneada de `[from, to)` (lo que cae dentro del origen) en partes por millón. Lo
    /// que queda fuera del área no está escaneado.
    fn coverage_ppm(&self, from: i64, to: i64) -> u32 {
        let total = to.min(self.dev.size() as i64) - from.max(0);
        if total <= 0 {
            return 0;
        }
        let a = from.max(self.area.start_byte as i64);
        let b = to.min(self.area.end_byte as i64);
        if b <= a {
            return 0;
        }
        let t = self.area.chunk_bytes as i64;
        let first = ((a - self.area.start_byte as i64) / t) as u64;
        let end = ((b - self.area.start_byte as i64 + t - 1) / t) as u64;
        let covered = (self.cov.count_in(first, end) as i64)
            .saturating_mul(t)
            .min(b - a);
        (i128::from(covered) * 1_000_000 / i128::from(total)) as u32
    }
}

/// Registro leído de nuevo para comprobar enlaces.
#[derive(Clone)]
struct Rec {
    in_use: bool,
    dir: bool,
    base: bool,
    seq: u16,
    parent: Option<(u64, u16)>,
    /// Runs de `$INDEX_ALLOCATION` de `$I30` en el registro base.
    index_runs: Option<Vec<mr_fs_ntfs::runs::Run>>,
}

/// Resultado de leer un registro: ilegible (no se comprueba), no válido o válido.
enum Read {
    Untrusted,
    Invalid,
    Valid(Box<Rec>),
}

struct Mft<'a> {
    frags: &'a [Frag],
    rs: u32,
    cache: HashMap<u64, Read>,
}

impl Mft<'_> {
    fn anchor_of(&self, n: u64) -> Option<i64> {
        self.frags
            .iter()
            .find(|f| (f.lo..=f.hi).contains(&n))
            .map(|f| f.anchor)
    }

    fn record(&mut self, ctx: &Ctx<'_>, n: u64) -> &Read {
        if self.cache.len() >= CACHE_RECORDS && !self.cache.contains_key(&n) {
            self.cache.clear();
        }
        let rs = self.rs;
        let anchor = self.anchor_of(n);
        self.cache.entry(n).or_insert_with(|| {
            let Some(a) = anchor else {
                return Read::Invalid;
            };
            let Some(pos) = mul(n, u64::from(rs)).and_then(|o| a.checked_add(o)) else {
                return Read::Invalid;
            };
            let Some(raw) = ctx.read(pos, rs as usize) else {
                return Read::Untrusted;
            };
            match FileRecord::parse(n, raw, rs) {
                Ok(r) if !r.number_mismatch() => Read::Valid(Box::new(rec_info(&r))),
                _ => Read::Invalid,
            }
        })
    }
}

fn rec_info(r: &FileRecord) -> Rec {
    let mut parent = None;
    let mut index_runs = None;
    for a in r.attributes() {
        let Ok(a) = a else { break };
        match (a.type_code, &a.body) {
            (types::FILE_NAME, AttrBody::Resident { value, .. }) if parent.is_none() => {
                if let Ok(f) = FileName::parse(value) {
                    parent = Some((f.parent.record, f.parent.sequence));
                }
            }
            (types::INDEX_ALLOCATION, AttrBody::NonResident(nr)) if a.name() == I30 => {
                index_runs = decode_runs(nr.mapping_pairs, nr.start_vcn, u64::MAX).ok();
            }
            _ => {}
        }
    }
    Rec {
        in_use: r.in_use(),
        dir: r.is_directory(),
        base: r.header().is_base(),
        seq: r.header().sequence,
        parent,
        index_runs,
    }
}

fn evaluate(ctx: &Ctx<'_>, start: i64, c: u32, rs: u32, g: &Group) -> Result<Option<Eval>> {
    let boot = g.primary.first().or(g.backup.first());
    let bps = boot.map_or(512, |b| b.bps);
    let c64 = u64::from(c);
    // Registro 0 en la posición que corresponde a este candidato.
    let rec0 = match (g.rec0.first(), boot) {
        (Some(m), _) => Some(m.clone()),
        (None, Some(b)) => {
            let a = mul(b.mft_lcn, c64).map(|o| start + o);
            db::load_meta(ctx.conn, ctx.job, Some(0))?
                .into_iter()
                .find(|m| Some(m.anchor) == a && m.record_size == rs && m.data.is_some())
        }
        (None, None) => None,
    };
    // Fragmentos de la MFT.
    let mut frags = Vec::new();
    if let Some(d) = rec0.as_ref().and_then(|m| m.data.as_ref()) {
        for r in &d.runs {
            let Some(l) = r.lcn else { continue };
            let (Some(lo_b), Some(hi_b), Some(ext0), Some(ext1)) = (
                r.vcn.checked_mul(c64),
                r.vcn.checked_add(r.length).and_then(|e| e.checked_mul(c64)),
                mul(l, c64),
                l.checked_add(r.length).and_then(|e| mul(e, c64)),
            ) else {
                continue;
            };
            let lo = lo_b.div_ceil(u64::from(rs));
            let Some(hi) = (hi_b / u64::from(rs)).checked_sub(1) else {
                continue;
            };
            if hi < lo {
                continue;
            }
            let Some(anchor) = mul(r.vcn, c64).map(|v| start + ext0 - v) else {
                continue;
            };
            frags.push(Frag {
                anchor,
                lo,
                hi,
                extent: Some((start + ext0, start + ext1)),
            });
        }
    } else if let Some(b) = boot {
        if let Some(o) = mul(b.mft_lcn, c64) {
            frags.push(Frag {
                anchor: start + o,
                lo: 0,
                hi: u64::from(u32::MAX),
                extent: None,
            });
        }
    }
    if frags.is_empty() {
        return Ok(None);
    }
    // Corridas propias, dañadas y ajenas.
    let mut own: Vec<(Frag, Run)> = Vec::new();
    let mut damaged = 0u64;
    let mut foreign = 0u64;
    let anchors: Vec<i64> = frags.iter().map(|f| f.anchor).collect();
    for f in &frags {
        for r in db::runs_for_key(
            ctx.conn,
            ctx.job,
            RunKind::File,
            rs,
            f.anchor,
            Some((f.lo, f.hi)),
        )? {
            own.push((*f, r));
        }
        for r in db::runs_for_key(
            ctx.conn,
            ctx.job,
            RunKind::FileBad,
            rs,
            f.anchor,
            Some((f.lo, f.hi)),
        )? {
            damaged += r.valid;
        }
    }
    let span = |f: &Frag| -> Option<(i64, i64)> {
        f.extent.or_else(|| {
            let mine: Vec<&Run> = own
                .iter()
                .filter(|(g, _)| g.anchor == f.anchor)
                .map(|(_, r)| r)
                .collect();
            Some((
                mine.iter().map(|r| r.pos_first()).min()?,
                mine.iter().map(|r| r.pos_end()).max()?,
            ))
        })
    };
    for f in &frags {
        if let Some((from, to)) = span(f) {
            for r in db::foreign_runs_in(ctx.conn, ctx.job, rs, &anchors, from, to)? {
                let rsi = i64::from(rs);
                let a = ((from - r.anchor) + rsi - 1)
                    .div_euclid(rsi)
                    .max(r.first as i64);
                let b = ((to - r.anchor) / rsi - 1).min(r.last as i64);
                if b >= a {
                    foreign += r.valid.min((b - a + 1) as u64);
                }
            }
        }
    }
    let own_records: u64 = own.iter().map(|(_, r)| r.valid).sum();
    let own_keys: BTreeSet<(u32, i64, u64)> =
        own.iter().map(|(_, r)| (rs, r.anchor, r.first)).collect();
    // Indicadores.
    let primary = if g.primary.is_empty() {
        ctx.absent(start, u64::from(bps))
    } else {
        Check::Yes
    };
    let total = boot.map(|b| b.total_sectors);
    let backup = if !g.backup.is_empty() {
        Check::Yes
    } else {
        match total.and_then(|t| mul(t, u64::from(bps))) {
            Some(o) => ctx.absent(start + o, u64::from(bps)),
            None => Check::NotApplicable,
        }
    };
    let f0 = frags[0];
    let mft = if own.iter().any(|(f, _)| f.anchor == f0.anchor) {
        Check::Yes
    } else {
        ctx.absent(f0.anchor + (f0.lo as i64) * i64::from(rs), u64::from(rs))
    };
    let mft_obj = Mft {
        frags: &frags,
        rs,
        cache: HashMap::new(),
    };
    let meta_at = |n: u64| -> Result<Option<MetaRow>> {
        let Some(a) = mft_obj.anchor_of(n) else {
            return Ok(None);
        };
        Ok(db::load_meta(ctx.conn, ctx.job, Some(n))?
            .into_iter()
            .find(|m| m.anchor == a && m.record_size == rs))
    };
    let mirr_lcn = match boot {
        Some(b) => Some(b.mirr_lcn),
        None => meta_at(1)?
            .and_then(|m| m.data)
            .and_then(|d| d.runs.first().and_then(|r| r.lcn)),
    };
    let mut used = own_keys.clone();
    let mirror = match mirr_lcn.and_then(|l| mul(l, c64)) {
        None => Check::NotApplicable,
        Some(o) => {
            let am = start + o;
            let runs = db::runs_for_key(ctx.conn, ctx.job, RunKind::File, rs, am, Some((0, 3)))?;
            if runs.is_empty() {
                ctx.absent(am, u64::from(rs))
            } else {
                used.extend(runs.iter().map(|r| (rs, r.anchor, r.first)));
                Check::Yes
            }
        }
    };
    let root = match meta_at(5)? {
        Some(m) if m.flags & 0x3 == 0x3 => Check::Yes,
        Some(_) => Check::No,
        None => match mft_obj.anchor_of(5) {
            Some(a) => ctx.absent(a + 5 * i64::from(rs), u64::from(rs)),
            None => Check::NotApplicable,
        },
    };
    let has_boot = primary == Check::Yes || backup == Check::Yes;
    let geometry = if has_boot {
        Check::NotApplicable
    } else {
        Check::Yes
    };
    let rec0_here = rec0.is_some();
    let mut references = Vec::new();
    if has_boot {
        references.push("boot".to_string());
    }
    if rec0_here {
        references.push("record0".to_string());
    }
    if mirror == Check::Yes {
        references.push("mirror".to_string());
    }
    // Tamaño.
    let extent_end = own.iter().map(|(_, r)| r.pos_end()).max().unwrap_or(start);
    let (size_bytes, size_estimated) = match total.and_then(|t| mul(t + 1, u64::from(bps))) {
        Some(s) => (s as u64, false),
        None => {
            let bitmap = meta_at(6)?
                .and_then(|m| m.data)
                .and_then(|d| d.size.checked_mul(8))
                .and_then(|cl| cl.checked_mul(c64));
            let floor = (extent_end - start).max(0) as u64;
            (bitmap.unwrap_or(0).max(floor), true)
        }
    };
    // Enlaces.
    let mut mft_obj = mft_obj;
    let position = LinkCount {
        kind: "position".into(),
        correct: own_records,
        checked: own_records + foreign,
    };
    let parent = check_parents(ctx, &mut mft_obj, &own);
    let end = start.saturating_add(i64::try_from(size_bytes).unwrap_or(i64::MAX));
    let index = check_indx(ctx, &mut mft_obj, start, end, c)?;
    let links = vec![position, parent, index];
    let mut cand = Candidate {
        ordinal: 0,
        fs: db::FS_NTFS.into(),
        serial: boot.map(|b| b.serial),
        start_byte: start,
        size_bytes,
        size_estimated,
        sector_size: bps,
        cluster_size: c,
        record_size: rs,
        mft_anchor: f0.anchor,
        version_of: None,
        confidence: Confidence::Valid,
        score: 0,
        indicators: Indicators {
            primary,
            backup,
            mft,
            mirror,
            root,
            geometry,
        },
        links,
        min_used_bytes: own_records * u64::from(rs),
        coverage_ppm: ctx.coverage_ppm(start, end),
        own_records,
        damaged_records: damaged,
        references,
    };
    let refs = cand.references.len();
    let correct = cand.links_correct();
    let checked = cand.links_checked();
    let coh = cand.coherence_ppm().unwrap_or(0);
    let mut hidden = (refs <= 1 && correct == 0) || (checked > 0 && coh < HIDE_COHERENCE_PPM);
    if own.is_empty() && refs <= 1 {
        hidden = true;
    }
    let both_boots = primary == Check::Yes && backup == Check::Yes;
    let valid =
        checked >= MIN_LINKS_VALID && coh >= VALID_COHERENCE_PPM && (both_boots || refs >= 2);
    let mut reasons = Vec::new();
    if !valid {
        if geometry == Check::Yes {
            reasons.push("geometry_without_boot");
        }
        if refs <= 1 {
            reasons.push("single_reference");
        }
        if checked < MIN_LINKS_VALID {
            reasons.push("few_links");
        }
        if checked > 0 && coh < VALID_COHERENCE_PPM {
            reasons.push("low_coherence");
        }
    }
    if cand.coverage_ppm < 1_000_000 {
        reasons.push("partial_coverage");
    }
    if mft == Check::Unverifiable
        || mirror == Check::Unverifiable
        || (primary == Check::Unverifiable && backup != Check::Yes)
    {
        reasons.push("unreliable_metadata");
    }
    let serials: BTreeSet<u64> = g
        .primary
        .iter()
        .chain(&g.backup)
        .map(|b| b.serial)
        .collect();
    if serials.len() > 1 {
        reasons.push("serial_conflict");
    }
    if !valid || !reasons.is_empty() {
        cand.confidence = Confidence::Suspicious(reasons.iter().map(|r| r.to_string()).collect());
    }
    cand.score = score(&cand);
    Ok(Some(Eval {
        cand,
        hidden,
        used,
        own_keys,
    }))
}

/// Número de bits significativos (logaritmo entero).
fn bitlen(v: u64) -> u64 {
    u64::from(64 - v.leading_zeros())
}

/// Puntuación (solo ordena): enlaces correctos (logarítmico), espacio usado (logarítmico) e
/// indicadores presentes.
fn score(c: &Candidate) -> u64 {
    bitlen(c.links_correct()) * 10_000
        + bitlen(c.min_used_bytes / 512) * 100
        + c.indicators.plus() * 10
}

/// Enlaces de padre: muestreo determinista por paso fijo sobre los números propios.
fn check_parents(ctx: &Ctx<'_>, mft: &mut Mft<'_>, own: &[(Frag, Run)]) -> LinkCount {
    let mut l = LinkCount {
        kind: "parent".into(),
        correct: 0,
        checked: 0,
    };
    let span: u64 = own.iter().map(|(_, r)| r.last - r.first + 1).sum();
    if span == 0 {
        return l;
    }
    let step = span.div_ceil(ctx.max_links).max(1);
    let mut k = 0u64;
    let mut base = 0u64;
    for (_, r) in own {
        let len = r.last - r.first + 1;
        while k < base + len {
            let n = r.first + (k - base);
            k += step;
            let child = match mft.record(ctx, n) {
                Read::Valid(rec) => (**rec).clone(),
                _ => continue,
            };
            let Some((pn, pseq)) = child.parent else {
                continue;
            };
            if !child.in_use || !child.base {
                continue;
            }
            match mft.record(ctx, pn) {
                Read::Untrusted => continue,
                Read::Invalid => l.checked += 1,
                Read::Valid(p) => {
                    l.checked += 1;
                    if p.in_use && p.dir && p.seq == pseq {
                        l.correct += 1;
                    }
                }
            }
        }
        base += len;
    }
    l
}

/// Enlaces de índice: cada `INDX` con dueño dentro del candidato está donde dicen los runs de
/// `$INDEX_ALLOCATION` de su directorio.
fn check_indx(ctx: &Ctx<'_>, mft: &mut Mft<'_>, start: i64, end: i64, c: u32) -> Result<LinkCount> {
    let mut l = LinkCount {
        kind: "index".into(),
        correct: 0,
        checked: 0,
    };
    let c64 = u64::from(c);
    for x in db::indx_in(ctx.conn, ctx.job, start, end, ctx.max_links)? {
        let IndxHit {
            pos,
            size,
            vcn,
            owner: Some((on, oseq)),
            ..
        } = x
        else {
            continue;
        };
        let owner = match mft.record(ctx, on) {
            Read::Untrusted => continue,
            Read::Invalid => None,
            Read::Valid(r) => Some((**r).clone()),
        };
        let Some(o) = owner.filter(|o| o.in_use && o.dir && o.seq == oseq) else {
            l.checked += 1;
            continue;
        };
        // Sin `$INDEX_ALLOCATION` en el registro base (lista de atributos): no se comprueba.
        let Some(runs) = o.index_runs else { continue };
        let unit = if u64::from(size) >= c64 { c64 } else { 512 };
        let expected = vcn.checked_mul(unit).and_then(|off| {
            let v = off / c64;
            runs.iter()
                .find(|r| v >= r.vcn && v < r.end_vcn())
                .and_then(|r| r.lcn.map(|lcn| (lcn + v - r.vcn, off % c64)))
                .and_then(|(lcn, rem)| mul(lcn, c64).map(|b| start + b + rem as i64))
        });
        l.checked += 1;
        if expected == Some(pos as i64) {
            l.correct += 1;
        }
    }
    Ok(l)
}

/// Ordena, oculta, marca versiones y numera.
fn present(mut evals: Vec<Eval>) -> Vec<Candidate> {
    evals.sort_by(|a, b| {
        b.cand
            .confidence
            .rank()
            .cmp(&a.cand.confidence.rank())
            .then(b.cand.score.cmp(&a.cand.score))
            .then(a.cand.start_byte.cmp(&b.cand.start_byte))
            .then(a.cand.cluster_size.cmp(&b.cand.cluster_size))
            .then(a.cand.record_size.cmp(&b.cand.record_size))
    });
    // Una sola referencia cuyas corridas ya explica un candidato mejor con dos o más referencias:
    // no se presenta.
    let mut explained: BTreeSet<(u32, i64, u64)> = BTreeSet::new();
    let mut kept: Vec<Eval> = Vec::new();
    for e in evals {
        if e.hidden {
            continue;
        }
        if e.cand.references.len() <= 1
            && !e.own_keys.is_empty()
            && e.own_keys.is_subset(&explained)
        {
            continue;
        }
        if e.cand.references.len() >= 2 {
            explained.extend(e.used.iter().copied());
        }
        kept.push(e);
    }
    let mut out: Vec<Candidate> = kept.into_iter().map(|e| e.cand).collect();
    // Versiones: mismo número de serie, otra geometría; la mejor es la principal.
    let mut main_of: HashMap<u64, u32> = HashMap::new();
    for (i, c) in out.iter_mut().enumerate() {
        c.ordinal = i as u32 + 1;
        if let Some(s) = c.serial.filter(|s| *s != 0) {
            match main_of.get(&s) {
                Some(&m) => {
                    c.version_of = Some(m);
                    let mut r = c.reasons();
                    r.push("version".into());
                    c.confidence = Confidence::Suspicious(r);
                }
                None => {
                    main_of.insert(s, c.ordinal);
                }
            }
        }
    }
    // Solape con un candidato válido de otra identidad.
    let valid: Vec<(i64, i64, Option<u64>, u32)> = out
        .iter()
        .filter(|c| c.is_valid())
        .map(|c| {
            (
                c.start_byte,
                c.start_byte + c.size_bytes as i64,
                c.serial,
                c.ordinal,
            )
        })
        .collect();
    for c in out.iter_mut().filter(|c| !c.is_valid()) {
        let end = c.start_byte + c.size_bytes as i64;
        if valid.iter().any(|&(a, b, s, o)| {
            o != c.ordinal && a < end && c.start_byte < b && (s != c.serial || s.is_none())
        }) {
            let mut r = c.reasons();
            if !r.iter().any(|x| x == "overlaps_valid") {
                r.push("overlaps_valid".into());
            }
            c.confidence = Confidence::Suspicious(r);
        }
    }
    out
}

fn json_list(v: &[String]) -> String {
    format!(
        "[{}]",
        v.iter()
            .map(|s| format!("\"{s}\""))
            .collect::<Vec<_>>()
            .join(",")
    )
}

/// Sustituye los candidatos guardados del trabajo.
fn save(conn: &Connection, job: i64, cands: &[Candidate]) -> Result<()> {
    conn.execute("DELETE FROM scan_candidates WHERE job_id = ?1", [job])?;
    for c in cands {
        let evidence = format!(
            "{{\"references\":{},\"links\":{{{}}}}}",
            json_list(&c.references),
            c.links
                .iter()
                .map(|l| format!("\"{}\":[{},{}]", l.kind, l.correct, l.checked))
                .collect::<Vec<_>>()
                .join(",")
        );
        conn.execute(
            "INSERT INTO scan_candidates (job_id, ordinal, fs, serial, start_byte, size_bytes,
                 size_estimated, sector_size, cluster_size, record_size, mft_anchor, version_of,
                 confidence, score, indicators, links_correct, links_checked, min_used_bytes,
                 coverage_ppm, own_records, damaged_records, reasons, evidence_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17,
                 ?18, ?19, ?20, ?21, ?22, ?23)",
            params![
                job,
                c.ordinal,
                c.fs,
                c.serial.map(|s| s as i64),
                c.start_byte,
                mr_store::to_i64(c.size_bytes)?,
                c.size_estimated,
                c.sector_size,
                c.cluster_size,
                c.record_size,
                c.mft_anchor,
                c.version_of,
                if c.is_valid() { "valid" } else { "suspicious" },
                mr_store::to_i64(c.score)?,
                c.indicators.text(),
                mr_store::to_i64(c.links_correct())?,
                mr_store::to_i64(c.links_checked())?,
                mr_store::to_i64(c.min_used_bytes)?,
                c.coverage_ppm,
                mr_store::to_i64(c.own_records)?,
                mr_store::to_i64(c.damaged_records)?,
                c.reasons().join(","),
                evidence,
            ],
        )?;
        let id = conn.last_insert_rowid();
        for l in &c.links {
            conn.execute(
                "INSERT INTO scan_links (candidate_id, kind, correct, checked) VALUES (?1, ?2, ?3, ?4)",
                params![id, l.kind, mr_store::to_i64(l.correct)?, mr_store::to_i64(l.checked)?],
            )?;
        }
    }
    Ok(())
}

/// Referencias guardadas en `evidence_json` (`"references":["boot",...]`).
fn parse_references(evidence: &str) -> Vec<String> {
    let Some(a) = evidence.find("\"references\":[") else {
        return Vec::new();
    };
    let rest = &evidence[a + 14..];
    let Some(b) = rest.find(']') else {
        return Vec::new();
    };
    rest[..b]
        .split(',')
        .map(|s| s.trim().trim_matches('"').to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Candidatos guardados de un trabajo (sin leer el origen), en el orden presentado.
pub fn load(conn: &Connection, job: i64) -> Result<Vec<Candidate>> {
    let mut st = conn.prepare(
        "SELECT id, ordinal, fs, serial, start_byte, size_bytes, size_estimated, sector_size,
                cluster_size, record_size, mft_anchor, version_of, confidence, score, indicators,
                min_used_bytes, coverage_ppm, own_records, damaged_records, reasons, evidence_json
         FROM scan_candidates WHERE job_id = ?1 ORDER BY ordinal",
    )?;
    let rows: Vec<(i64, Candidate)> = st
        .query_map([job], |r| {
            let reasons: String = r.get(19)?;
            let conf: String = r.get(12)?;
            let ind: String = r.get(14)?;
            let evidence: String = r.get(20)?;
            Ok((
                r.get(0)?,
                Candidate {
                    ordinal: r.get(1)?,
                    fs: r.get(2)?,
                    serial: r.get::<_, Option<i64>>(3)?.map(|s| s as u64),
                    start_byte: r.get(4)?,
                    size_bytes: r.get::<_, i64>(5)? as u64,
                    size_estimated: r.get(6)?,
                    sector_size: r.get(7)?,
                    cluster_size: r.get(8)?,
                    record_size: r.get(9)?,
                    mft_anchor: r.get(10)?,
                    version_of: r.get(11)?,
                    confidence: if conf == "valid" {
                        Confidence::Valid
                    } else {
                        Confidence::Suspicious(
                            reasons
                                .split(',')
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                                .collect(),
                        )
                    },
                    score: r.get::<_, i64>(13)? as u64,
                    indicators: Indicators::parse(&ind).unwrap_or(Indicators {
                        primary: Check::NotApplicable,
                        backup: Check::NotApplicable,
                        mft: Check::NotApplicable,
                        mirror: Check::NotApplicable,
                        root: Check::NotApplicable,
                        geometry: Check::NotApplicable,
                    }),
                    links: Vec::new(),
                    min_used_bytes: r.get::<_, i64>(15)? as u64,
                    coverage_ppm: r.get(16)?,
                    own_records: r.get::<_, i64>(17)? as u64,
                    damaged_records: r.get::<_, i64>(18)? as u64,
                    references: parse_references(&evidence),
                },
            ))
        })?
        .collect::<std::result::Result<_, _>>()?;
    let mut out = Vec::with_capacity(rows.len());
    let mut ls = conn.prepare(
        "SELECT kind, correct, checked FROM scan_links WHERE candidate_id = ?1 ORDER BY rowid",
    )?;
    for (id, mut c) in rows {
        c.links = ls
            .query_map([id], |r| {
                Ok(LinkCount {
                    kind: r.get(0)?,
                    correct: r.get::<_, i64>(1)? as u64,
                    checked: r.get::<_, i64>(2)? as u64,
                })
            })?
            .collect::<std::result::Result<_, _>>()?;
        out.push(c);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indicators_round_trip() {
        let i = Indicators {
            primary: Check::Yes,
            backup: Check::No,
            mft: Check::Unverifiable,
            mirror: Check::Outside,
            root: Check::Yes,
            geometry: Check::NotApplicable,
        };
        assert_eq!(i.text(), "P+ Cx M? mo R+ G-");
        assert_eq!(Indicators::parse(&i.text()), Some(i));
        assert_eq!(Indicators::parse("P+"), None);
    }

    #[test]
    fn references_round_trip() {
        let e = "{\"references\":[\"boot\",\"mirror\"],\"links\":{}}";
        assert_eq!(parse_references(e), vec!["boot", "mirror"]);
        assert!(parse_references("{\"references\":[]}").is_empty());
    }
}

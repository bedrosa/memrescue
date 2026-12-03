-- MemRescue: migración de la base de datos de trabajo a la versión 2 (escaneo completo, #83, ADR-032).
-- Regla de siempre: solo metadatos, posiciones, recuentos y estado de reanudación; nunca bytes del
-- origen ni contenido recuperado. Detalle de cada tabla en docs/formatos/escaneo.md.
-- Las posiciones son bytes del origen como enteros con signo (un anclaje puede quedar antes del
-- inicio de la imagen); los números de serie de 64 bits se guardan con su patrón de bits.

-- Área, parámetros, huella del origen y contadores confirmados de un trabajo `full_scan`.
CREATE TABLE scan_area (
    job_id             INTEGER PRIMARY KEY REFERENCES jobs (id) ON DELETE CASCADE,
    start_byte         INTEGER NOT NULL CHECK (start_byte >= 0),
    end_byte           INTEGER NOT NULL CHECK (end_byte > start_byte),
    chunk_bytes        INTEGER NOT NULL CHECK (chunk_bytes >= 512),
    chunk_count        INTEGER NOT NULL CHECK (chunk_count > 0),
    mode               TEXT    NOT NULL CHECK (mode IN ('linear', 'jump')),
    families           TEXT    NOT NULL,
    retries            INTEGER NOT NULL CHECK (retries >= 0),
    commit_chunks      INTEGER NOT NULL CHECK (commit_chunks > 0),
    max_runs           INTEGER NOT NULL CHECK (max_runs > 0),
    max_singletons     INTEGER NOT NULL CHECK (max_singletons > 0),
    source_path        TEXT    NOT NULL,
    source_size        INTEGER NOT NULL CHECK (source_size >= 0),
    sector_size        INTEGER NOT NULL CHECK (sector_size >= 512),
    chunks_done        INTEGER NOT NULL DEFAULT 0,
    chunks_sparse      INTEGER NOT NULL DEFAULT 0,
    chunks_unreliable  INTEGER NOT NULL DEFAULT 0,
    bytes_read         INTEGER NOT NULL DEFAULT 0,
    sectors_unreadable INTEGER NOT NULL DEFAULT 0,
    sectors_skipped    INTEGER NOT NULL DEFAULT 0,
    hits_file          INTEGER NOT NULL DEFAULT 0,
    hits_file_bad      INTEGER NOT NULL DEFAULT 0,
    hits_boot          INTEGER NOT NULL DEFAULT 0,
    hits_indx          INTEGER NOT NULL DEFAULT 0,
    hits_unverifiable  INTEGER NOT NULL DEFAULT 0,
    rows_runs          INTEGER NOT NULL DEFAULT 0,
    rows_singletons    INTEGER NOT NULL DEFAULT 0,
    limit_reached      INTEGER NOT NULL DEFAULT 0 CHECK (limit_reached IN (0, 1))
) STRICT;

-- Tramos cubiertos fuera del orden de la secuencia (expansión local), fusionados. Los tramos de la
-- secuencia anteriores al último punto de control están cubiertos por definición.
CREATE TABLE scan_coverage (
    job_id      INTEGER NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    first_chunk INTEGER NOT NULL CHECK (first_chunk >= 0),
    end_chunk   INTEGER NOT NULL,
    PRIMARY KEY (job_id, first_chunk),
    CHECK (end_chunk > first_chunk)
) STRICT;

-- Cola de expansión pendiente en el último punto de control.
CREATE TABLE scan_queue (
    job_id INTEGER NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    chunk  INTEGER NOT NULL CHECK (chunk >= 0),
    PRIMARY KEY (job_id, chunk)
) STRICT;

-- Sectores no fiables vistos (como el mapa de validez; acotado, los recuentos exactos están en
-- scan_area).
CREATE TABLE scan_unreliable (
    id     INTEGER PRIMARY KEY,
    job_id INTEGER NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    lba    INTEGER NOT NULL CHECK (lba >= 0),
    count  INTEGER NOT NULL CHECK (count > 0),
    state  TEXT    NOT NULL CHECK (state IN ('unreadable', 'skipped'))
) STRICT;

CREATE INDEX scan_unreliable_lba ON scan_unreliable (job_id, lba);

-- Corridas de registros FILE con el mismo anclaje `anchor = posición - número × record_size`.
CREATE TABLE scan_runs (
    id          INTEGER PRIMARY KEY,
    job_id      INTEGER NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    fs          TEXT    NOT NULL,
    kind        TEXT    NOT NULL CHECK (kind IN ('file', 'file_bad')),
    record_size INTEGER NOT NULL CHECK (record_size >= 512),
    anchor      INTEGER NOT NULL,
    num_first   INTEGER NOT NULL CHECK (num_first >= 0),
    num_last    INTEGER NOT NULL,
    valid       INTEGER NOT NULL CHECK (valid > 0),
    in_use      INTEGER NOT NULL DEFAULT 0,
    dirs        INTEGER NOT NULL DEFAULT 0,
    lsn_min     INTEGER NOT NULL DEFAULT 0,
    lsn_max     INTEGER NOT NULL DEFAULT 0,
    CHECK (num_last >= num_first)
) STRICT;

CREATE INDEX scan_runs_key ON scan_runs (job_id, fs, kind, record_size, anchor, num_first);

-- Sectores de arranque NTFS válidos.
CREATE TABLE scan_boots (
    job_id        INTEGER NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    pos           INTEGER NOT NULL CHECK (pos >= 0),
    bps           INTEGER NOT NULL,
    cluster_size  INTEGER NOT NULL,
    total_sectors INTEGER NOT NULL,
    mft_lcn       INTEGER NOT NULL,
    mirr_lcn      INTEGER NOT NULL,
    record_size   INTEGER NOT NULL,
    index_size    INTEGER NOT NULL,
    serial        INTEGER NOT NULL,
    PRIMARY KEY (job_id, pos)
) STRICT;

-- Registros FILE de metadatos (números 0 a 15) con lo necesario para deducir la geometría.
CREATE TABLE scan_mft_meta (
    job_id         INTEGER NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    pos            INTEGER NOT NULL CHECK (pos >= 0),
    record_size    INTEGER NOT NULL,
    anchor         INTEGER NOT NULL,
    number         INTEGER NOT NULL CHECK (number BETWEEN 0 AND 15),
    sequence       INTEGER NOT NULL,
    flags          INTEGER NOT NULL,
    data_start_vcn INTEGER,
    data_last_vcn  INTEGER,
    data_allocated INTEGER,
    data_size      INTEGER,
    data_runs      TEXT,
    PRIMARY KEY (job_id, pos)
) STRICT;

CREATE INDEX scan_mft_meta_number ON scan_mft_meta (job_id, number, anchor);

-- Nodos INDX de índices de nombres con su VCN y su directorio dueño (padre de sus entradas).
CREATE TABLE scan_indx (
    job_id       INTEGER NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    pos          INTEGER NOT NULL CHECK (pos >= 0),
    size         INTEGER NOT NULL,
    vcn          INTEGER NOT NULL,
    owner_record INTEGER,
    owner_seq    INTEGER,
    entries      INTEGER NOT NULL,
    PRIMARY KEY (job_id, pos)
) STRICT;

-- Candidatos de volumen (derivados: se recalculan desde lo anterior).
CREATE TABLE scan_candidates (
    id              INTEGER PRIMARY KEY,
    job_id          INTEGER NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    ordinal         INTEGER NOT NULL,
    fs              TEXT    NOT NULL,
    serial          INTEGER,
    start_byte      INTEGER NOT NULL,
    size_bytes      INTEGER NOT NULL,
    size_estimated  INTEGER NOT NULL CHECK (size_estimated IN (0, 1)),
    sector_size     INTEGER NOT NULL,
    cluster_size    INTEGER NOT NULL,
    record_size     INTEGER NOT NULL,
    mft_anchor      INTEGER NOT NULL,
    version_of      INTEGER,
    confidence      TEXT    NOT NULL CHECK (confidence IN ('valid', 'suspicious')),
    score           INTEGER NOT NULL,
    indicators      TEXT    NOT NULL,
    links_correct   INTEGER NOT NULL,
    links_checked   INTEGER NOT NULL,
    min_used_bytes  INTEGER NOT NULL,
    coverage_ppm    INTEGER NOT NULL,
    own_records     INTEGER NOT NULL,
    damaged_records INTEGER NOT NULL,
    reasons         TEXT    NOT NULL,
    evidence_json   TEXT    NOT NULL
) STRICT;

CREATE INDEX scan_candidates_job ON scan_candidates (job_id, ordinal);

-- Recuentos de enlaces comprobados por candidato y clase de enlace.
CREATE TABLE scan_links (
    candidate_id INTEGER NOT NULL REFERENCES scan_candidates (id) ON DELETE CASCADE,
    kind         TEXT    NOT NULL,
    correct      INTEGER NOT NULL CHECK (correct >= 0),
    checked      INTEGER NOT NULL CHECK (checked >= correct),
    PRIMARY KEY (candidate_id, kind)
) STRICT;

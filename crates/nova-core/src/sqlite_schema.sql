-- Schema 9. Readers check the DDL against sqlite_master.
CREATE TABLE meta (
  key TEXT PRIMARY KEY,
  value TEXT NOT NULL
);
CREATE TABLE files (
  id INT PRIMARY KEY NOT NULL CHECK(id > 0),
  name TEXT NOT NULL,
  folded_name TEXT NOT NULL,
  root BLOB,
  size INTEGER NOT NULL,
  added_at INTEGER NOT NULL,
  fields TEXT NOT NULL DEFAULT '{}' CHECK (json_type(fields) = 'object'),
  source TEXT CHECK (source IS NULL OR json_type(source) = 'object'),
  plain BLOB,
  files TEXT CHECK (files IS NULL OR json_type(files) = 'object'),
  words TEXT,
  CHECK (root IS NOT NULL OR source IS NOT NULL OR files IS NOT NULL),
  CHECK ((files IS NULL) = (words IS NULL))
);
CREATE INDEX files_by_name ON files (folded_name, id);
CREATE INDEX files_by_size ON files (size, id);
CREATE TABLE file_fields (
  file_id INTEGER NOT NULL REFERENCES files (id) ON DELETE CASCADE,
  key TEXT NOT NULL,
  value TEXT NOT NULL COLLATE NOCASE
);
CREATE INDEX file_fields_by_key ON file_fields (key, value);
CREATE INDEX file_fields_by_file ON file_fields (file_id);
CREATE VIRTUAL TABLE files_fts USING fts4 (name, fields, words, tokenize=unicode61);
CREATE TRIGGER files_ai AFTER INSERT ON files BEGIN
  INSERT INTO files_fts (docid, name, fields, words) VALUES (new.id, new.name, new.fields, new.words);
  INSERT INTO file_fields (file_id, key, value)
    SELECT new.id, f.key, CASE f.type WHEN 'true' THEN 'true' WHEN 'false' THEN 'false' ELSE f.value END
    FROM json_each(new.fields) AS f WHERE f.type NOT IN ('array', 'null');
  INSERT INTO file_fields (file_id, key, value)
    SELECT new.id, f.key, CASE e.type WHEN 'true' THEN 'true' WHEN 'false' THEN 'false' ELSE e.value END
    FROM json_each(new.fields) AS f, json_each(f.value) AS e WHERE f.type = 'array' AND e.type <> 'null';
END;
CREATE TRIGGER files_bd BEFORE DELETE ON files BEGIN
  DELETE FROM files_fts WHERE docid = old.id;
  DELETE FROM file_fields WHERE file_id = old.id;
END;
CREATE TRIGGER files_bu BEFORE UPDATE ON files BEGIN
  DELETE FROM files_fts WHERE docid = old.id;
  DELETE FROM file_fields WHERE file_id = old.id;
END;
CREATE TRIGGER files_au AFTER UPDATE ON files BEGIN
  INSERT INTO files_fts (docid, name, fields, words) VALUES (new.id, new.name, new.fields, new.words);
  INSERT INTO file_fields (file_id, key, value)
    SELECT new.id, f.key, CASE f.type WHEN 'true' THEN 'true' WHEN 'false' THEN 'false' ELSE f.value END
    FROM json_each(new.fields) AS f WHERE f.type NOT IN ('array', 'null');
  INSERT INTO file_fields (file_id, key, value)
    SELECT new.id, f.key, CASE e.type WHEN 'true' THEN 'true' WHEN 'false' THEN 'false' ELSE e.value END
    FROM json_each(new.fields) AS f, json_each(f.value) AS e WHERE f.type = 'array' AND e.type <> 'null';
END;
-- Recheck rows where SQLite tokenization or folding can miss a match.
CREATE INDEX files_recheck ON files (id) WHERE
  length(CAST(name AS BLOB)) != length(name) OR
  length(CAST(fields AS BLOB)) != length(fields) OR
  length(CAST(words AS BLOB)) != length(words) OR
  instr(fields, '\') OR instr(fields, '[[') OR instr(fields, ',[');
-- Record the first pre-edit state since the last publication.
CREATE TABLE publish_dirty (
  id INTEGER PRIMARY KEY,
  root BLOB,
  size INTEGER,
  source TEXT,
  files TEXT
);
CREATE TRIGGER publish_insert AFTER INSERT ON files
WHEN EXISTS (SELECT 1 FROM meta WHERE key='checkpoint') BEGIN
  INSERT OR IGNORE INTO publish_dirty(id) VALUES(new.id);
END;
CREATE TRIGGER publish_delete BEFORE DELETE ON files
WHEN EXISTS (SELECT 1 FROM meta WHERE key='checkpoint') BEGIN
  INSERT OR IGNORE INTO publish_dirty VALUES(old.id,old.root,old.size,old.source,old.files);
END;
CREATE TRIGGER publish_update BEFORE UPDATE ON files
WHEN EXISTS (SELECT 1 FROM meta WHERE key='checkpoint') BEGIN
  INSERT OR IGNORE INTO publish_dirty VALUES(old.id,old.root,old.size,old.source,old.files);
  INSERT OR IGNORE INTO publish_dirty(id) VALUES(new.id);
END;

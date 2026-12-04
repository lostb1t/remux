-- Typo-tolerant title search over the library's movies and series.
--
-- `media_search_titles` holds one row per title a movie or series is known
-- by: `media.title` (language '') and each `media_translations` title. The
-- triggers below keep it in step with both tables, so every write path is
-- covered. `media_search_titles_fts` indexes those titles as trigrams
-- (external content, so the text is stored once).
CREATE TABLE IF NOT EXISTS media_search_titles (
    id       INTEGER PRIMARY KEY,
    media_id BLOB    NOT NULL,
    language TEXT    NOT NULL,
    title    TEXT    NOT NULL,
    UNIQUE (media_id, language)
);

CREATE VIRTUAL TABLE IF NOT EXISTS media_search_titles_fts USING fts5(
    title,
    content = 'media_search_titles',
    content_rowid = 'id',
    tokenize = 'trigram remove_diacritics 1'
);

CREATE TRIGGER IF NOT EXISTS media_search_titles_ai AFTER INSERT ON media_search_titles BEGIN
    INSERT INTO media_search_titles_fts (rowid, title) VALUES (new.id, new.title);
END;

CREATE TRIGGER IF NOT EXISTS media_search_titles_ad AFTER DELETE ON media_search_titles BEGIN
    INSERT INTO media_search_titles_fts (media_search_titles_fts, rowid, title)
    VALUES ('delete', old.id, old.title);
END;

CREATE TRIGGER IF NOT EXISTS media_search_titles_au AFTER UPDATE OF title ON media_search_titles BEGIN
    INSERT INTO media_search_titles_fts (media_search_titles_fts, rowid, title)
    VALUES ('delete', old.id, old.title);
    INSERT INTO media_search_titles_fts (rowid, title) VALUES (new.id, new.title);
END;

-- media.title, as language ''.
CREATE TRIGGER IF NOT EXISTS media_title_search_ai AFTER INSERT ON media
WHEN new.kind IN ('movie', 'series') BEGIN
    INSERT INTO media_search_titles (media_id, language, title)
    VALUES (new.id, '', new.title)
    ON CONFLICT (media_id, language) DO UPDATE SET title = excluded.title
    WHERE title IS NOT excluded.title;
END;

CREATE TRIGGER IF NOT EXISTS media_title_search_au AFTER UPDATE OF id, title, kind ON media
WHEN old.id IS NOT new.id OR old.title IS NOT new.title OR old.kind IS NOT new.kind BEGIN
    DELETE FROM media_search_titles
    WHERE media_id = old.id AND (old.id IS NOT new.id OR new.kind NOT IN ('movie', 'series'));
    INSERT INTO media_search_titles (media_id, language, title)
    SELECT new.id, '', new.title WHERE new.kind IN ('movie', 'series')
    ON CONFLICT (media_id, language) DO UPDATE SET title = excluded.title
    WHERE title IS NOT excluded.title;
END;

CREATE TRIGGER IF NOT EXISTS media_title_search_ad AFTER DELETE ON media
WHEN old.kind IN ('movie', 'series') BEGIN
    DELETE FROM media_search_titles WHERE media_id = old.id;
END;

-- media_translations.title, under its language.
CREATE TRIGGER IF NOT EXISTS media_translation_title_search_ai AFTER INSERT ON media_translations
WHEN new.kind IN ('movie', 'series') AND trim(coalesce(new.title, '')) != '' BEGIN
    INSERT INTO media_search_titles (media_id, language, title)
    VALUES (new.media_id, new.language, new.title)
    ON CONFLICT (media_id, language) DO UPDATE SET title = excluded.title
    WHERE title IS NOT excluded.title;
END;

CREATE TRIGGER IF NOT EXISTS media_translation_title_search_au
AFTER UPDATE OF media_id, language, kind, title ON media_translations
WHEN old.media_id IS NOT new.media_id OR old.language IS NOT new.language
    OR old.kind IS NOT new.kind OR old.title IS NOT new.title BEGIN
    DELETE FROM media_search_titles
    WHERE media_id = old.media_id AND language = old.language;
    INSERT INTO media_search_titles (media_id, language, title)
    SELECT new.media_id, new.language, new.title
    WHERE new.kind IN ('movie', 'series') AND trim(coalesce(new.title, '')) != ''
    ON CONFLICT (media_id, language) DO UPDATE SET title = excluded.title;
END;

CREATE TRIGGER IF NOT EXISTS media_translation_title_search_ad AFTER DELETE ON media_translations
BEGIN
    DELETE FROM media_search_titles
    WHERE media_id = old.media_id AND language = old.language;
END;

INSERT INTO media_search_titles (media_id, language, title)
SELECT id, '', title FROM media WHERE kind IN ('movie', 'series');

INSERT OR IGNORE INTO media_search_titles (media_id, language, title)
SELECT media_id, language, title FROM media_translations
WHERE kind IN ('movie', 'series') AND trim(coalesce(title, '')) != '';

INSERT INTO media_search_titles_fts (media_search_titles_fts) VALUES ('optimize');

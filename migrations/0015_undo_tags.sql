-- Tags can get another name or kind, which can be undone too.
CREATE TRIGGER undo_tags_update AFTER UPDATE ON tags
WHEN (SELECT change_id FROM current_change) IS NOT NULL BEGIN
    INSERT INTO undo_log (change_id, tbl, row_key, sql) SELECT change_id, 'tags', old.id,
        'UPDATE tags SET name = ' || quote(old.name) || ', key = ' || quote(old.key) || ', kind = ' || quote(old.kind)
        || ' WHERE id = ' || quote(old.id)
        FROM current_change;
END;

-- A deleted object takes its import mapping with it. SQLite may give the id of
-- a deleted row to the next one, which a later import must not take for the
-- object it once created.

CREATE INDEX import_source_aurora ON import_source (kind, aurora_id);

CREATE TRIGGER import_source_forget_column AFTER DELETE ON "column" BEGIN
    DELETE FROM import_source WHERE kind = 'column' AND aurora_id = OLD.id;
END;

CREATE TRIGGER import_source_forget_type AFTER DELETE ON issue_type BEGIN
    DELETE FROM import_source WHERE kind = 'type' AND aurora_id = OLD.id;
END;

CREATE TRIGGER import_source_forget_label AFTER DELETE ON label BEGIN
    DELETE FROM import_source WHERE kind = 'label' AND aurora_id = OLD.id;
END;

CREATE TRIGGER import_source_forget_initiative AFTER DELETE ON initiative BEGIN
    DELETE FROM import_source WHERE kind = 'initiative' AND aurora_id = OLD.id;
END;

CREATE TRIGGER import_source_forget_issue AFTER DELETE ON issue BEGIN
    DELETE FROM import_source WHERE kind = 'issue' AND aurora_id = OLD.id;
END;

CREATE TRIGGER import_source_forget_comment AFTER DELETE ON comment BEGIN
    DELETE FROM import_source WHERE kind = 'comment' AND aurora_id = OLD.id;
END;

CREATE TRIGGER import_source_forget_document AFTER DELETE ON document BEGIN
    DELETE FROM import_source WHERE kind = 'document' AND aurora_id = OLD.id;
END;

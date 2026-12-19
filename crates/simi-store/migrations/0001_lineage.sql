-- Which record was made from which (spec REC-26). A node key is `<kind>:<id>` in its owner's one
-- spelling. Rows are only added, never changed or removed, and no foreign key ties them to the
-- records they name, so deleting a record leaves its edges.
CREATE TABLE lineage_parents (
    child TEXT NOT NULL,
    parent TEXT NOT NULL,
    relation TEXT NOT NULL,
    recorded_at_ms INTEGER NOT NULL,
    PRIMARY KEY (child, parent, relation),
    CHECK (child <> parent)
) WITHOUT ROWID;

CREATE INDEX lineage_parents_by_parent ON lineage_parents (parent, recorded_at_ms);

-- This binding belongs to the database, not to an import or recovery point.
CREATE TABLE account (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    aci BLOB NOT NULL CHECK (length(aci) = 16)
);

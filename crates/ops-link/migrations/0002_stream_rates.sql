-- A missing group takes its default rate.
CREATE TABLE stream_rates (
    "group" TEXT PRIMARY KEY CHECK ("group" IN ('radio', 'ip')),
    hz INTEGER NOT NULL CHECK (hz BETWEEN 1 AND 50)
) STRICT;

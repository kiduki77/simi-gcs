-- The capture records and calibration files an imported sortie carried (spec REC-28), kept so a
-- later export writes them as they came. `captures` is the archive's captures.jsonl text,
-- `calibrations` a JSON array of its calibration files in name order. Both are NULL when the
-- archive did not include captures.
ALTER TABLE sortie_context ADD COLUMN captures TEXT;
ALTER TABLE sortie_context ADD COLUMN calibrations TEXT;

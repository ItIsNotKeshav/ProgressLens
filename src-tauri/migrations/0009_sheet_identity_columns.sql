-- Remember which columns identify a student (roll number and name) for each
-- sheet, so a later change to header detection never re-keys existing data.
ALTER TABLE sheets ADD COLUMN roll_key TEXT;
ALTER TABLE sheets ADD COLUMN name_key TEXT;

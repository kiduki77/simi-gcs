-- One row per user who saved preferences. prefs_json holds the whole
-- normalized document; a user without a row gets the defaults. The row goes
-- with its user, so a reused id starts from the defaults.
CREATE TABLE user_preferences (
    user_id INTEGER PRIMARY KEY REFERENCES users (id) ON DELETE CASCADE,
    prefs_json TEXT NOT NULL
        CHECK (json_valid(prefs_json) AND json_type(prefs_json) = 'object')
) STRICT;

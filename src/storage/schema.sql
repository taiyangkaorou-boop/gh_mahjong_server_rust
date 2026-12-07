CREATE TABLE IF NOT EXISTS accounts (
    uid BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    name TEXT NOT NULL UNIQUE,
    pass_hash TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS sessions (
    uid BIGINT PRIMARY KEY REFERENCES accounts(uid),
    token_hash BYTEA UNIQUE NOT NULL,
    expires_at TIMESTAMPTZ NOT NULL
);
CREATE TABLE IF NOT EXISTS friend_requests (
    sender BIGINT NOT NULL REFERENCES accounts(uid),
    recipient BIGINT NOT NULL REFERENCES accounts(uid),
    PRIMARY KEY (sender, recipient), CHECK (sender <> recipient)
);
CREATE INDEX IF NOT EXISTS requests_by_recipient ON friend_requests(recipient);
CREATE TABLE IF NOT EXISTS friends (
    lo BIGINT NOT NULL REFERENCES accounts(uid),
    hi BIGINT NOT NULL REFERENCES accounts(uid),
    PRIMARY KEY (lo, hi), CHECK (lo < hi)
);
CREATE INDEX IF NOT EXISTS friends_by_hi ON friends(hi);
CREATE TABLE IF NOT EXISTS matches (
    match_id TEXT PRIMARY KEY,
    room_id TEXT NOT NULL,
    finished_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    hu_kind INTEGER NOT NULL,
    fan INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS match_seats (
    match_id TEXT NOT NULL REFERENCES matches(match_id),
    uid BIGINT NOT NULL CHECK (uid <> 0),
    account_uid BIGINT GENERATED ALWAYS AS (CASE WHEN uid > 0 THEN uid END) STORED REFERENCES accounts(uid),
    seat SMALLINT NOT NULL,
    score INTEGER NOT NULL,
    replay JSONB NOT NULL,
    PRIMARY KEY (match_id, uid), UNIQUE (match_id, seat),
    CHECK (seat BETWEEN 0 AND 3)
);
CREATE INDEX IF NOT EXISTS matches_by_user ON match_seats(uid);

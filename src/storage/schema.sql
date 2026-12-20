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

-- v0.2.0 只新增表，旧局不需要回填，也不会追记为段位赛。
-- 每次取得咨询锁都递增代号。旧进程的连接池即使自动重连也不能再推进牌局。
CREATE TABLE IF NOT EXISTS room_writer (
    singleton BOOLEAN PRIMARY KEY DEFAULT TRUE CHECK (singleton),
    generation BIGINT NOT NULL CHECK (generation > 0)
);
CREATE TABLE IF NOT EXISTS active_rooms (
    room_id TEXT PRIMARY KEY,
    match_id TEXT NOT NULL UNIQUE,
    header JSONB NOT NULL,
    last_step INTEGER NOT NULL DEFAULT 0 CHECK (last_step >= 0),
    in_play BOOLEAN NOT NULL DEFAULT TRUE
);
CREATE TABLE IF NOT EXISTS active_moves (
    match_id TEXT NOT NULL REFERENCES active_rooms(match_id) ON DELETE CASCADE,
    step INTEGER NOT NULL CHECK (step > 0),
    action JSONB NOT NULL,
    PRIMARY KEY(match_id,step)
);
CREATE TABLE IF NOT EXISTS competition_hands (
    match_id TEXT PRIMARY KEY REFERENCES matches(match_id),
    competition_id TEXT NOT NULL,
    hand SMALLINT NOT NULL CHECK(hand BETWEEN 1 AND 16),
    ranked BOOLEAN NOT NULL,
    winner BIGINT,
    discarder BIGINT,
    UNIQUE(competition_id,hand)
);
CREATE TABLE IF NOT EXISTS competition_scores (
    match_id TEXT NOT NULL REFERENCES competition_hands(match_id),
    uid BIGINT NOT NULL REFERENCES accounts(uid),
    total INTEGER NOT NULL,
    placement SMALLINT NOT NULL CHECK(placement BETWEEN 1 AND 4),
    standard_twelfths INTEGER CHECK(standard_twelfths BETWEEN 0 AND 48),
    PRIMARY KEY(match_id,uid)
);
CREATE INDEX IF NOT EXISTS final_scores_by_player ON competition_scores(uid)
    WHERE standard_twelfths IS NOT NULL;
CREATE TABLE IF NOT EXISTS replay_shares (
    code_hash BYTEA PRIMARY KEY,
    match_id TEXT NOT NULL,
    owner BIGINT NOT NULL,
    UNIQUE(match_id,owner),
    FOREIGN KEY(match_id,owner) REFERENCES match_seats(match_id,uid)
);
CREATE TABLE IF NOT EXISTS replay_favorites (
    uid BIGINT NOT NULL REFERENCES accounts(uid),
    match_id TEXT NOT NULL REFERENCES matches(match_id),
    source_hash BYTEA REFERENCES replay_shares(code_hash) ON DELETE CASCADE,
    saved_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY(uid,match_id)
);
CREATE TABLE IF NOT EXISTS table_pairs (
    game_id TEXT NOT NULL,
    lo BIGINT NOT NULL REFERENCES accounts(uid),
    hi BIGINT NOT NULL REFERENCES accounts(uid),
    played_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY(game_id,lo,hi), CHECK(lo<hi)
);
CREATE INDEX IF NOT EXISTS recent_pair ON table_pairs(lo,hi,played_at);
CREATE INDEX IF NOT EXISTS pair_expiry ON table_pairs(played_at);
CREATE TABLE IF NOT EXISTS reviews (
    id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    kind TEXT NOT NULL CHECK(kind IN ('report','same_ip','same_table','one_way','multi_login')),
    actor BIGINT NOT NULL REFERENCES accounts(uid),
    target BIGINT NOT NULL REFERENCES accounts(uid),
    context_id TEXT NOT NULL,
    detail TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    resolution TEXT,
    resolved_at TIMESTAMPTZ,
    UNIQUE(kind,actor,target,context_id)
);
CREATE INDEX IF NOT EXISTS open_reviews ON reviews(id) WHERE resolved_at IS NULL;
CREATE TABLE IF NOT EXISTS bans (
    uid BIGINT PRIMARY KEY REFERENCES accounts(uid),
    until_at TIMESTAMPTZ NOT NULL,
    reason TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS gm_actions (
    id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    target BIGINT NOT NULL REFERENCES accounts(uid),
    kind TEXT NOT NULL,
    reason TEXT NOT NULL,
    review_id BIGINT REFERENCES reviews(id)
);

-- 通知玩家前先持久保存结算与本人视角。每场按盘号依次归档，重试保留原始编号和正文。
CREATE TABLE IF NOT EXISTS settlement_jobs (
    match_id TEXT PRIMARY KEY,
    group_id TEXT NOT NULL,
    hand SMALLINT NOT NULL CHECK (hand BETWEEN 1 AND 16),
    payload BYTEA NOT NULL,
    digest BYTEA NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 0,
    next_try TIMESTAMPTZ NOT NULL DEFAULT now() + interval '1 second',
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE(group_id,hand)
);
CREATE INDEX IF NOT EXISTS settlement_due ON settlement_jobs(next_try,created_at);
CREATE TABLE IF NOT EXISTS settlement_receipts (
    match_id TEXT PRIMARY KEY REFERENCES matches(match_id),
    digest BYTEA NOT NULL
);
CREATE TABLE IF NOT EXISTS competition_dissolutions (
    competition_id TEXT PRIMARY KEY,
    dissolved_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- 旧比赛可从 competition_hands 推导来源。给新单盘补充分类，无需改写旧战绩。
CREATE TABLE IF NOT EXISTS match_modes (
    match_id TEXT PRIMARY KEY REFERENCES matches(match_id),
    mode SMALLINT NOT NULL CHECK (mode BETWEEN 1 AND 5)
);

-- 原版整场缺省十六盘，额外存储通过新队列选择的场长。
CREATE TABLE IF NOT EXISTS competition_formats (
    competition_id TEXT PRIMARY KEY,
    total_hands SMALLINT NOT NULL CHECK (total_hands IN (4,8,16))
);

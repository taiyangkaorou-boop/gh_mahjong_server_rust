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
    replay JSONB NOT NULL DEFAULT '[]'::jsonb,
    replay_bin BYTEA,
    PRIMARY KEY (match_id, uid), UNIQUE (match_id, seat),
    CHECK (seat BETWEEN 0 AND 3)
);
ALTER TABLE match_seats ADD COLUMN IF NOT EXISTS replay_bin BYTEA;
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

-- 补齐高频查询索引。
CREATE INDEX IF NOT EXISTS competition_hands_series_ranked
    ON competition_hands(competition_id, hand) WHERE ranked;
CREATE INDEX IF NOT EXISTS competition_hands_one_way
    ON competition_hands(competition_id, discarder, winner)
    WHERE discarder IS NOT NULL AND winner IS NOT NULL;
CREATE INDEX IF NOT EXISTS competition_hands_official
    ON competition_hands(match_id) WHERE ranked AND hand = 16;

-- 触发器维护的增量汇总表，消除全历史实时扫描。
CREATE TABLE IF NOT EXISTS schema_migrations (
    name TEXT PRIMARY KEY
);
CREATE TABLE IF NOT EXISTS official_ranking_totals (
    uid BIGINT PRIMARY KEY REFERENCES accounts(uid),
    standard_twelfths BIGINT NOT NULL CHECK (standard_twelfths >= 0),
    games BIGINT NOT NULL CHECK (games > 0)
);
CREATE INDEX IF NOT EXISTS official_ranking_order
    ON official_ranking_totals(standard_twelfths DESC, uid ASC);

CREATE TABLE IF NOT EXISTS player_ratings (
    uid BIGINT PRIMARY KEY REFERENCES accounts(uid),
    rating INTEGER NOT NULL,
    rated_series BIGINT NOT NULL CHECK (rated_series >= 0)
);
CREATE TABLE IF NOT EXISTS player_rating_events (
    uid BIGINT NOT NULL REFERENCES accounts(uid),
    competition_id TEXT NOT NULL,
    match_id TEXT NOT NULL REFERENCES matches(match_id),
    finished_at TIMESTAMPTZ NOT NULL,
    placement SMALLINT NOT NULL CHECK (placement BETWEEN 1 AND 4),
    delta INTEGER NOT NULL,
    PRIMARY KEY (uid, competition_id)
);
CREATE INDEX IF NOT EXISTS player_rating_events_recent
    ON player_rating_events(uid, finished_at DESC, match_id DESC);

CREATE TABLE IF NOT EXISTS player_mode_stats (
    uid BIGINT NOT NULL REFERENCES accounts(uid),
    mode SMALLINT NOT NULL CHECK (mode BETWEEN 0 AND 5),
    hands BIGINT NOT NULL DEFAULT 0,
    wins BIGINT NOT NULL DEFAULT 0,
    self_draws BIGINT NOT NULL DEFAULT 0,
    discard_wins BIGINT NOT NULL DEFAULT 0,
    rob_kong_wins BIGINT NOT NULL DEFAULT 0,
    draws BIGINT NOT NULL DEFAULT 0,
    dealt_in BIGINT NOT NULL DEFAULT 0,
    robbed_kongs BIGINT NOT NULL DEFAULT 0,
    false_hu BIGINT NOT NULL DEFAULT 0,
    total_score BIGINT NOT NULL DEFAULT 0,
    fan_sum BIGINT NOT NULL DEFAULT 0,
    max_fan INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (uid, mode)
);
CREATE TABLE IF NOT EXISTS player_series_stats (
    uid BIGINT PRIMARY KEY REFERENCES accounts(uid),
    completed_series BIGINT NOT NULL DEFAULT 0,
    first_places BIGINT NOT NULL DEFAULT 0
);

CREATE OR REPLACE FUNCTION gbmj_apply_mode_stat(
    p_uid BIGINT, p_mode SMALLINT, p_hu_kind INTEGER, p_fan INTEGER, p_score INTEGER
) RETURNS VOID LANGUAGE plpgsql AS $$
DECLARE
    v_won BOOLEAN := (p_hu_kind BETWEEN 1 AND 3 AND p_score > 0);
BEGIN
    IF p_uid <= 0 THEN RETURN; END IF;
    INSERT INTO player_mode_stats(
        uid, mode, hands, wins, self_draws, discard_wins, rob_kong_wins,
        draws, dealt_in, robbed_kongs, false_hu, total_score, fan_sum, max_fan
    ) VALUES (
        p_uid, p_mode, 1,
        CASE WHEN v_won THEN 1 ELSE 0 END,
        CASE WHEN v_won AND p_hu_kind = 1 THEN 1 ELSE 0 END,
        CASE WHEN v_won AND p_hu_kind = 2 THEN 1 ELSE 0 END,
        CASE WHEN v_won AND p_hu_kind = 3 THEN 1 ELSE 0 END,
        CASE WHEN p_hu_kind = 0 THEN 1 ELSE 0 END,
        CASE WHEN p_hu_kind = 2 AND p_score < -8 THEN 1 ELSE 0 END,
        CASE WHEN p_hu_kind = 3 AND p_score < -8 THEN 1 ELSE 0 END,
        CASE WHEN p_hu_kind = 4 AND p_score < 0 THEN 1 ELSE 0 END,
        p_score,
        CASE WHEN v_won THEN p_fan ELSE 0 END,
        CASE WHEN v_won THEN p_fan ELSE 0 END
    ) ON CONFLICT (uid, mode) DO UPDATE SET
        hands = player_mode_stats.hands + 1,
        wins = player_mode_stats.wins + EXCLUDED.wins,
        self_draws = player_mode_stats.self_draws + EXCLUDED.self_draws,
        discard_wins = player_mode_stats.discard_wins + EXCLUDED.discard_wins,
        rob_kong_wins = player_mode_stats.rob_kong_wins + EXCLUDED.rob_kong_wins,
        draws = player_mode_stats.draws + EXCLUDED.draws,
        dealt_in = player_mode_stats.dealt_in + EXCLUDED.dealt_in,
        robbed_kongs = player_mode_stats.robbed_kongs + EXCLUDED.robbed_kongs,
        false_hu = player_mode_stats.false_hu + EXCLUDED.false_hu,
        total_score = player_mode_stats.total_score + EXCLUDED.total_score,
        fan_sum = player_mode_stats.fan_sum + EXCLUDED.fan_sum,
        max_fan = GREATEST(player_mode_stats.max_fan, EXCLUDED.max_fan);
END $$;

CREATE OR REPLACE FUNCTION gbmj_remove_mode_stat(
    p_uid BIGINT, p_mode SMALLINT, p_hu_kind INTEGER, p_fan INTEGER, p_score INTEGER
) RETURNS VOID LANGUAGE plpgsql AS $$
DECLARE
    v_won BOOLEAN := (p_hu_kind BETWEEN 1 AND 3 AND p_score > 0);
    v_hands BIGINT;
    v_max INTEGER;
BEGIN
    IF p_uid <= 0 THEN RETURN; END IF;
    UPDATE player_mode_stats SET
        hands = hands - 1,
        wins = wins - CASE WHEN v_won THEN 1 ELSE 0 END,
        self_draws = self_draws - CASE WHEN v_won AND p_hu_kind = 1 THEN 1 ELSE 0 END,
        discard_wins = discard_wins - CASE WHEN v_won AND p_hu_kind = 2 THEN 1 ELSE 0 END,
        rob_kong_wins = rob_kong_wins - CASE WHEN v_won AND p_hu_kind = 3 THEN 1 ELSE 0 END,
        draws = draws - CASE WHEN p_hu_kind = 0 THEN 1 ELSE 0 END,
        dealt_in = dealt_in - CASE WHEN p_hu_kind = 2 AND p_score < -8 THEN 1 ELSE 0 END,
        robbed_kongs = robbed_kongs - CASE WHEN p_hu_kind = 3 AND p_score < -8 THEN 1 ELSE 0 END,
        false_hu = false_hu - CASE WHEN p_hu_kind = 4 AND p_score < 0 THEN 1 ELSE 0 END,
        total_score = total_score - p_score,
        fan_sum = fan_sum - CASE WHEN v_won THEN p_fan ELSE 0 END
    WHERE uid = p_uid AND mode = p_mode
    RETURNING hands, max_fan INTO v_hands, v_max;
    IF NOT FOUND THEN RETURN; END IF;
    IF v_hands <= 0 THEN
        DELETE FROM player_mode_stats WHERE uid = p_uid AND mode = p_mode;
    ELSIF v_won AND v_max = p_fan THEN
        UPDATE player_mode_stats SET max_fan = COALESCE((
            SELECT max(m.fan)
              FROM match_seats s
              JOIN matches m USING(match_id)
              LEFT JOIN match_modes mm USING(match_id)
              LEFT JOIN competition_hands h USING(match_id)
             WHERE s.uid = p_uid
               AND COALESCE(mm.mode, CASE WHEN h.ranked THEN 5 WHEN h.hand IS NOT NULL THEN 1 ELSE 0 END)::smallint = p_mode
               AND m.hu_kind BETWEEN 1 AND 3 AND s.score > 0
        ), 0)
        WHERE uid = p_uid AND mode = p_mode;
    END IF;
END $$;

CREATE OR REPLACE FUNCTION gbmj_on_match_seat_insert() RETURNS TRIGGER LANGUAGE plpgsql AS $$
DECLARE
    v_hu_kind INTEGER;
    v_fan INTEGER;
    v_mode SMALLINT;
BEGIN
    IF NEW.uid <= 0 THEN RETURN NEW; END IF;
    SELECT m.hu_kind, m.fan,
           COALESCE(mm.mode, CASE WHEN h.ranked THEN 5 WHEN h.hand IS NOT NULL THEN 1 ELSE 0 END)::smallint
      INTO v_hu_kind, v_fan, v_mode
      FROM matches m
      LEFT JOIN match_modes mm USING(match_id)
      LEFT JOIN competition_hands h USING(match_id)
     WHERE m.match_id = NEW.match_id;
    PERFORM gbmj_apply_mode_stat(NEW.uid, v_mode, v_hu_kind, v_fan, NEW.score);
    RETURN NEW;
END $$;
DROP TRIGGER IF EXISTS trg_match_seat_stats ON match_seats;
CREATE TRIGGER trg_match_seat_stats
    AFTER INSERT ON match_seats
    FOR EACH ROW EXECUTE FUNCTION gbmj_on_match_seat_insert();

CREATE OR REPLACE FUNCTION gbmj_on_match_mode_insert() RETURNS TRIGGER LANGUAGE plpgsql AS $$
DECLARE
    v_old_mode SMALLINT;
    v_hu_kind INTEGER;
    v_fan INTEGER;
    v_seat RECORD;
BEGIN
    SELECT m.hu_kind, m.fan,
           COALESCE(CASE WHEN h.ranked THEN 5 WHEN h.hand IS NOT NULL THEN 1 ELSE 0 END, 0)::smallint
      INTO v_hu_kind, v_fan, v_old_mode
      FROM matches m
      LEFT JOIN competition_hands h USING(match_id)
     WHERE m.match_id = NEW.match_id;
    IF v_old_mode = NEW.mode THEN RETURN NEW; END IF;
    FOR v_seat IN
        SELECT uid, score FROM match_seats WHERE match_id = NEW.match_id AND uid > 0 ORDER BY uid
    LOOP
        PERFORM gbmj_remove_mode_stat(v_seat.uid, v_old_mode, v_hu_kind, v_fan, v_seat.score);
        PERFORM gbmj_apply_mode_stat(v_seat.uid, NEW.mode, v_hu_kind, v_fan, v_seat.score);
    END LOOP;
    RETURN NEW;
END $$;
DROP TRIGGER IF EXISTS trg_match_mode_stats ON match_modes;
CREATE TRIGGER trg_match_mode_stats
    AFTER INSERT ON match_modes
    FOR EACH ROW EXECUTE FUNCTION gbmj_on_match_mode_insert();

CREATE OR REPLACE FUNCTION gbmj_on_competition_hand_insert() RETURNS TRIGGER LANGUAGE plpgsql AS $$
DECLARE
    v_new_mode SMALLINT := CASE WHEN NEW.ranked THEN 5 ELSE 1 END;
    v_hu_kind INTEGER;
    v_fan INTEGER;
    v_seat RECORD;
BEGIN
    IF EXISTS (SELECT 1 FROM match_modes WHERE match_id = NEW.match_id) THEN
        RETURN NEW;
    END IF;
    SELECT hu_kind, fan INTO v_hu_kind, v_fan FROM matches WHERE match_id = NEW.match_id;
    FOR v_seat IN
        SELECT uid, score FROM match_seats WHERE match_id = NEW.match_id AND uid > 0 ORDER BY uid
    LOOP
        PERFORM gbmj_remove_mode_stat(v_seat.uid, 0::smallint, v_hu_kind, v_fan, v_seat.score);
        PERFORM gbmj_apply_mode_stat(v_seat.uid, v_new_mode, v_hu_kind, v_fan, v_seat.score);
    END LOOP;
    RETURN NEW;
END $$;
DROP TRIGGER IF EXISTS trg_competition_hand_stats ON competition_hands;
CREATE TRIGGER trg_competition_hand_stats
    AFTER INSERT ON competition_hands
    FOR EACH ROW EXECUTE FUNCTION gbmj_on_competition_hand_insert();

CREATE OR REPLACE FUNCTION gbmj_on_competition_score_insert() RETURNS TRIGGER LANGUAGE plpgsql AS $$
DECLARE
    v_hand RECORD;
    v_total_hands SMALLINT;
    v_ranked_count BIGINT;
    v_final_count BIGINT;
    v_ev RECORD;
BEGIN
    IF NEW.standard_twelfths IS NULL THEN RETURN NEW; END IF;
    INSERT INTO player_series_stats(uid, completed_series, first_places)
    VALUES (NEW.uid, 1, CASE WHEN NEW.placement = 1 THEN 1 ELSE 0 END)
    ON CONFLICT (uid) DO UPDATE SET
        completed_series = player_series_stats.completed_series + 1,
        first_places = player_series_stats.first_places + EXCLUDED.first_places;

    SELECT h.competition_id, h.hand, h.ranked, m.finished_at
      INTO v_hand
      FROM competition_hands h
      JOIN matches m USING(match_id)
     WHERE h.match_id = NEW.match_id;

    IF v_hand.ranked AND v_hand.hand = 16 THEN
        INSERT INTO official_ranking_totals(uid, standard_twelfths, games)
        VALUES (NEW.uid, NEW.standard_twelfths::bigint, 1)
        ON CONFLICT (uid) DO UPDATE SET
            standard_twelfths = official_ranking_totals.standard_twelfths + EXCLUDED.standard_twelfths,
            games = official_ranking_totals.games + 1;
    END IF;

    IF NOT v_hand.ranked THEN RETURN NEW; END IF;
    SELECT COALESCE(total_hands, 16::smallint) INTO v_total_hands
      FROM competition_formats WHERE competition_id = v_hand.competition_id;
    IF NOT FOUND THEN v_total_hands := 16; END IF;
    IF v_hand.hand <> v_total_hands THEN RETURN NEW; END IF;
    IF EXISTS (SELECT 1 FROM competition_dissolutions WHERE competition_id = v_hand.competition_id) THEN
        RETURN NEW;
    END IF;
    SELECT count(*) INTO v_final_count
      FROM competition_scores WHERE match_id = NEW.match_id AND standard_twelfths IS NOT NULL;
    IF v_final_count <> 4 THEN RETURN NEW; END IF;
    SELECT count(*) INTO v_ranked_count
      FROM competition_hands WHERE competition_id = v_hand.competition_id AND ranked;
    IF v_ranked_count <> v_total_hands THEN RETURN NEW; END IF;

    FOR v_ev IN
        WITH deltas AS (
            SELECT s.uid, s.placement,
                   sum(CASE WHEN s.total > o.total THEN 8 WHEN s.total < o.total THEN -8 ELSE 0 END)::integer AS delta
              FROM competition_scores s
              JOIN competition_scores o USING(match_id)
             WHERE s.match_id = NEW.match_id AND s.standard_twelfths IS NOT NULL
             GROUP BY s.uid, s.placement
             ORDER BY s.uid
        ), inserted AS (
            INSERT INTO player_rating_events(uid, competition_id, match_id, finished_at, placement, delta)
            SELECT uid, v_hand.competition_id, NEW.match_id, v_hand.finished_at, placement, delta
              FROM deltas
            ON CONFLICT (uid, competition_id) DO NOTHING
            RETURNING uid, delta
        )
        SELECT uid, delta FROM inserted ORDER BY uid
    LOOP
        INSERT INTO player_ratings(uid, rating, rated_series)
        VALUES (v_ev.uid, 1500 + v_ev.delta, 1)
        ON CONFLICT (uid) DO UPDATE SET
            rating = player_ratings.rating + EXCLUDED.rating - 1500,
            rated_series = player_ratings.rated_series + 1;
    END LOOP;
    RETURN NEW;
END $$;
DROP TRIGGER IF EXISTS trg_competition_score_summaries ON competition_scores;
CREATE TRIGGER trg_competition_score_summaries
    AFTER INSERT ON competition_scores
    FOR EACH ROW EXECUTE FUNCTION gbmj_on_competition_score_insert();

CREATE OR REPLACE FUNCTION gbmj_on_competition_dissolution_insert() RETURNS TRIGGER LANGUAGE plpgsql AS $$
DECLARE
    v_ev RECORD;
BEGIN
    FOR v_ev IN
        DELETE FROM player_rating_events
         WHERE competition_id = NEW.competition_id
        RETURNING uid, delta
    LOOP
        UPDATE player_ratings
           SET rating = rating - v_ev.delta,
               rated_series = rated_series - 1
         WHERE uid = v_ev.uid;
    END LOOP;
    RETURN NEW;
END $$;
DROP TRIGGER IF EXISTS trg_competition_dissolution_ratings ON competition_dissolutions;
CREATE TRIGGER trg_competition_dissolution_ratings
    AFTER INSERT ON competition_dissolutions
    FOR EACH ROW EXECUTE FUNCTION gbmj_on_competition_dissolution_insert();

-- 升级旧库时一次性回填汇总表，后续新局均由触发器增量维护。
DO $$ BEGIN
    IF NOT EXISTS (SELECT 1 FROM schema_migrations WHERE name = 'summary_tables_v1') THEN
        TRUNCATE official_ranking_totals, player_rating_events, player_ratings,
                 player_mode_stats, player_series_stats;

        INSERT INTO official_ranking_totals(uid, standard_twelfths, games)
        SELECT s.uid, sum(s.standard_twelfths)::bigint, count(*)
          FROM competition_scores s JOIN competition_hands h USING(match_id)
         WHERE h.ranked AND h.hand = 16 AND s.standard_twelfths IS NOT NULL
         GROUP BY s.uid;

        INSERT INTO player_series_stats(uid, completed_series, first_places)
        SELECT uid, count(*), count(*) FILTER (WHERE placement = 1)
          FROM competition_scores
         WHERE standard_twelfths IS NOT NULL
         GROUP BY uid;

        INSERT INTO player_mode_stats(
            uid, mode, hands, wins, self_draws, discard_wins, rob_kong_wins,
            draws, dealt_in, robbed_kongs, false_hu, total_score, fan_sum, max_fan
        )
        SELECT s.uid,
               COALESCE(mm.mode, CASE WHEN h.ranked THEN 5 WHEN h.hand IS NOT NULL THEN 1 ELSE 0 END)::smallint AS mode,
               count(*),
               count(*) FILTER (WHERE m.hu_kind BETWEEN 1 AND 3 AND s.score > 0),
               count(*) FILTER (WHERE m.hu_kind = 1 AND s.score > 0),
               count(*) FILTER (WHERE m.hu_kind = 2 AND s.score > 0),
               count(*) FILTER (WHERE m.hu_kind = 3 AND s.score > 0),
               count(*) FILTER (WHERE m.hu_kind = 0),
               count(*) FILTER (WHERE m.hu_kind = 2 AND s.score < -8),
               count(*) FILTER (WHERE m.hu_kind = 3 AND s.score < -8),
               count(*) FILTER (WHERE m.hu_kind = 4 AND s.score < 0),
               COALESCE(sum(s.score), 0),
               COALESCE(sum(m.fan) FILTER (WHERE m.hu_kind BETWEEN 1 AND 3 AND s.score > 0), 0),
               COALESCE(max(m.fan) FILTER (WHERE m.hu_kind BETWEEN 1 AND 3 AND s.score > 0), 0)
          FROM match_seats s
          JOIN matches m USING(match_id)
          LEFT JOIN match_modes mm USING(match_id)
          LEFT JOIN competition_hands h USING(match_id)
         WHERE s.uid > 0
         GROUP BY 1, 2;

        INSERT INTO player_rating_events(uid, competition_id, match_id, finished_at, placement, delta)
        SELECT s.uid, h.competition_id, h.match_id, m.finished_at, s.placement,
               sum(CASE WHEN s.total > o.total THEN 8 WHEN s.total < o.total THEN -8 ELSE 0 END)::integer
          FROM competition_scores s
          JOIN competition_hands h USING(match_id)
          JOIN matches m USING(match_id)
          JOIN competition_scores o USING(match_id)
          LEFT JOIN competition_formats f USING(competition_id)
         WHERE h.ranked
           AND h.hand = COALESCE(f.total_hands, 16)
           AND s.standard_twelfths IS NOT NULL
           AND NOT EXISTS (SELECT 1 FROM competition_dissolutions d WHERE d.competition_id = h.competition_id)
           AND h.hand = (SELECT count(*) FROM competition_hands k WHERE k.competition_id = h.competition_id AND k.ranked)
         GROUP BY s.uid, h.competition_id, h.match_id, m.finished_at, s.placement
        HAVING count(*) = 4 AND count(o.standard_twelfths) = 4;

        INSERT INTO player_ratings(uid, rating, rated_series)
        SELECT uid, (1500::bigint + sum(delta))::integer, count(*)
          FROM player_rating_events
         GROUP BY uid;

        INSERT INTO schema_migrations(name) VALUES ('summary_tables_v1');
    END IF;
END $$;

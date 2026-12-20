#include "rule_engine.h"
#include "fan.h"
#include <algorithm>
#include <cstring>

namespace {
using namespace mahjong;

uint64_t bit(int id) { return UINT64_C(1) << (id - 1); }

bool can_form_melds(const uint8_t suit[9]) {
    uint8_t c[9];
    std::memcpy(c, suit, 9);
    for (int r = 0; r < 9; ++r) {
        const uint8_t rem = static_cast<uint8_t>(c[r] % 3);
        if (!rem) continue;
        if (r > 6 || c[r + 1] < rem || c[r + 2] < rem) return false;
        c[r + 1] -= rem;
        c[r + 2] -= rem;
    }
    return true;
}

bool can_form_melds_and_pair(const uint8_t suit[9]) {
    uint8_t c[9];
    std::memcpy(c, suit, 9);
    for (int r = 0; r < 9; ++r) {
        if (c[r] < 2) continue;
        c[r] -= 2;
        if (can_form_melds(c)) return true;
        c[r] += 2;
    }
    return false;
}

bool is_complete_basic_hand(const uint8_t counts[34]) {
    int pairs = 0;
    for (int s = 0; s < 3; ++s) {
        int sum = 0;
        for (int r = 0; r < 9; ++r) sum += counts[s * 9 + r];
        if (sum % 3 == 1) return false;
        if (sum % 3 == 2) {
            if (++pairs > 1 || !can_form_melds_and_pair(&counts[s * 9])) return false;
        } else if (!can_form_melds(&counts[s * 9])) {
            return false;
        }
    }
    for (int h = 27; h < 34; ++h) {
        if (counts[h] == 1 || counts[h] == 4) return false;
        if (counts[h] == 2 && ++pairs > 1) return false;
    }
    return pairs == 1;
}

uint64_t basic_hu_waits(const uint8_t counts[34]) {
    int bad_groups = 0;
    int bad_group = -1;
    int pair_count = 0;
    int pair_groups[2] = {-1, -1};
    int suit_sum[3] = {};
    for (int s = 0; s < 3; ++s) {
        const uint8_t *suit = &counts[s * 9];
        int sum = 0;
        for (int r = 0; r < 9; ++r) sum += suit[r];
        suit_sum[s] = sum;
        const int mod = sum % 3;
        if (mod == 0) {
            if (!can_form_melds(suit)) {
                ++bad_groups;
                bad_group = s;
            }
        } else if (mod == 2) {
            if (can_form_melds_and_pair(suit)) {
                if (pair_count < 2) pair_groups[pair_count] = s;
                ++pair_count;
            } else {
                ++bad_groups;
                bad_group = s;
            }
        } else {
            ++bad_groups;
            bad_group = s;
        }
        if (bad_groups >= 2) return 0;
    }
    for (int h = 27; h < 34; ++h) {
        const uint8_t n = counts[h];
        const int g = 3 + (h - 27);
        if (n == 4) return 0;
        if (n == 2) {
            if (pair_count < 2) pair_groups[pair_count] = g;
            ++pair_count;
        } else if (n == 1) {
            ++bad_groups;
            bad_group = g;
            if (bad_groups >= 2) return 0;
        }
    }
    uint64_t waits = 0;
    if (bad_groups == 1) {
        if (pair_count >= 2) return 0;
        const bool need_pair = (pair_count == 0);
        if (bad_group < 3) {
            const int s = bad_group;
            if ((suit_sum[s] + 1) % 3 != (need_pair ? 2 : 0)) return 0;
            uint8_t suit[9];
            std::memcpy(suit, &counts[s * 9], 9);
            for (int r = 0; r < 9; ++r) {
                if (suit[r] >= 4) continue;
                const bool near = suit[r] > 0 || (r > 0 && suit[r - 1] > 0) ||
                                  (r < 8 && suit[r + 1] > 0);
                if (!near) continue;
                ++suit[r];
                const bool ok = need_pair ? can_form_melds_and_pair(suit) : can_form_melds(suit);
                --suit[r];
                if (ok) waits |= bit(s * 9 + r + 1);
            }
        } else {
            const int h = 27 + (bad_group - 3);
            if (need_pair && counts[h] == 1) waits |= bit(h + 1);
        }
        return waits;
    }
    if (pair_count != 2) return 0;
    for (int i = 0; i < 2; ++i) {
        const int g = pair_groups[i];
        if (g < 3) {
            const int s = g;
            uint8_t suit[9];
            std::memcpy(suit, &counts[s * 9], 9);
            for (int r = 0; r < 9; ++r) {
                if (suit[r] >= 4) continue;
                ++suit[r];
                const bool ok = can_form_melds(suit);
                --suit[r];
                if (ok) waits |= bit(s * 9 + r + 1);
            }
        } else {
            const int h = 27 + (g - 3);
            if (counts[h] == 2) waits |= bit(h + 1);
        }
    }
    return waits;
}

uint64_t candidate_waits_mask(const uint8_t counts[34], uint8_t meld_count) {
    uint64_t mask = basic_hu_waits(counts);
    uint64_t hand_mask = 0;
    bool all_distinct = true;
    for (int i = 0; i < 34; ++i) {
        if (counts[i]) {
            hand_mask |= (UINT64_C(1) << i);
            if (counts[i] > 1) all_distinct = false;
        }
    }
    const uint64_t suited_mask = hand_mask & ((UINT64_C(1) << 27) - 1);
    static constexpr uint64_t A = 0x49;  // ranks 1,4,7
    static constexpr uint64_t B = 0x92;  // ranks 2,5,8
    static constexpr uint64_t C = 0x124; // ranks 3,6,9
    static constexpr uint64_t KNITTED[6] = {
        A | (B << 9) | (C << 18),
        A | (C << 9) | (B << 18),
        B | (A << 9) | (C << 18),
        B | (C << 9) | (A << 18),
        C | (A << 9) | (B << 18),
        C | (B << 9) | (A << 18),
    };
    if (meld_count == 0) {
        // Seven Pairs / Shifting Seven Pairs
        int odd_count = 0;
        int odd_idx = -1;
        for (int i = 0; i < 34; ++i) {
            if (counts[i] & 1) {
                ++odd_count;
                odd_idx = i;
                if (odd_count > 1) break;
            }
        }
        if (odd_count == 1 && counts[odd_idx] < 4) {
            mask |= bit(odd_idx + 1);
        }
        // Thirteen Orphans
        static constexpr uint64_t TH = (UINT64_C(1) << 0) | (UINT64_C(1) << 8) |
                                       (UINT64_C(1) << 9) | (UINT64_C(1) << 17) |
                                       (UINT64_C(1) << 18) | (UINT64_C(1) << 26) |
                                       (UINT64_C(0x7F) << 27);
        if ((hand_mask & ~TH) == 0) {
            int unique_th = 0;
            uint64_t tmp = hand_mask;
            while (tmp) {
                tmp &= tmp - 1;
                ++unique_th;
            }
            if (unique_th == 13) {
                mask |= TH;
            } else if (unique_th == 12) {
                mask |= (TH & ~hand_mask);
            }
        }
        // Lesser / Greater Honors and Knitted Tiles
        if (all_distinct) {
            static constexpr uint64_t HONORS = UINT64_C(0x7F) << 27;
            for (uint64_t k : KNITTED) {
                if ((suited_mask & k) == suited_mask) {
                    mask |= ((k | HONORS) & ~hand_mask);
                }
            }
        }
    }
    if (meld_count <= 1) {
        // Knitted Straight basic hand
        for (uint64_t k : KNITTED) {
            const uint64_t missing = k & ~suited_mask;
            if (missing == 0) {
                uint8_t rem[34];
                std::memcpy(rem, counts, 34);
                uint64_t bits = k;
                for (int i = 0; i < 27; ++i) {
                    if (bits & (UINT64_C(1) << i)) --rem[i];
                }
                mask |= basic_hu_waits(rem);
            } else if ((missing & (missing - 1)) == 0) {
                uint8_t rem[34];
                std::memcpy(rem, counts, 34);
                const uint64_t present = k & ~missing;
                for (int i = 0; i < 27; ++i) {
                    if (present & (UINT64_C(1) << i)) --rem[i];
                }
                if (is_complete_basic_hand(rem)) {
                    mask |= missing;
                }
            }
        }
    }
    return mask;
}

bool validate_hand(const gbmj_hand &in, int fulu_copies[35]) {
    if (in.meld_count > 4 || in.last > 34 ||
        in.prevailing < TILE_E || in.prevailing > TILE_N ||
        in.seat_wind < TILE_E || in.seat_wind > TILE_N ||
        in.self_draw > 1 || in.fourth_tile > 1 || in.last_wall_tile > 1 || in.kong > 1) {
        return false;
    }
    std::memset(fulu_copies, 0, sizeof(int) * 35);
    bool has_gang = false;
    for (int i = 0; i < in.meld_count; ++i) {
        const gbmj_meld &m = in.melds[i];
        if (!m.tile || m.tile > 34) return false;
        const Tile tile(m.tile);
        switch (m.kind) {
        case 3:
            if (!tile.IsShu() || tile.Rank() < 2 || tile.Rank() > 8) return false;
            if (m.offer < 1 || m.offer > 3) return false;
            ++fulu_copies[m.tile - 1];
            ++fulu_copies[m.tile];
            ++fulu_copies[m.tile + 1];
            break;
        case 4:
            if (m.offer < 1 || m.offer > 3) return false;
            fulu_copies[m.tile] += 3;
            break;
        case 5:
            if (m.offer < 1 || m.offer > 3) return false;
            fulu_copies[m.tile] += 4;
            has_gang = true;
            break;
        case 6:
            if (m.offer != 0) return false;
            fulu_copies[m.tile] += 4;
            has_gang = true;
            break;
        case 7:
            if (m.offer < 5 || m.offer > 7) return false;
            fulu_copies[m.tile] += 4;
            has_gang = true;
            break;
        default:
            return false;
        }
    }
    int standing_sum = 0;
    for (int id = 1; id <= 34; ++id) {
        const int count = in.counts[id - 1];
        if (count + fulu_copies[id] + (in.last == id) > 4) return false;
        standing_sum += count;
    }
    if (standing_sum + in.meld_count * 3 != 13) return false;
    if (in.last && in.fourth_tile && in.counts[in.last - 1] > 0) return false;
    if (in.kong && in.self_draw && !has_gang) return false;
    if (in.kong && !in.self_draw &&
        (in.last_wall_tile || in.counts[in.last - 1] + fulu_copies[in.last] > 0)) {
        return false;
    }
    return true;
}

bool build_hand(const gbmj_hand &in, Handtiles &hand) {
    int copies[35] = {};
    for (int i = 0; i < in.meld_count; ++i) {
        const gbmj_meld &m = in.melds[i];
        const Tile tile(m.tile);
        int type;
        switch (m.kind) {
        case 3: type = PACK_TYPE_SHUNZI; break;
        case 4: type = PACK_TYPE_KEZI; break;
        case 5: case 6: case 7: type = PACK_TYPE_GANG; break;
        default: return false;
        }
        hand.fulu.emplace_back(type, tile, 0, m.offer);
        for (Tile t : hand.fulu.back().GetAllTile()) {
            ++copies[t.GetId()];
            ++hand.fulu_table[t.GetId()];
        }
    }
    for (int id = 1; id <= 34; ++id) {
        int count = in.counts[id - 1];
        hand.lipai.insert(hand.lipai.end(), count, Tile(id));
        hand.lipai_table[id] = count;
    }
    hand.lipai.emplace_back(in.last, in.self_draw ? 1 : 2);
    ++hand.lipai_table[in.last];
    for (int i = 0; i < 8; ++i) {
        const bool seen = (in.flowers & (1u << i)) != 0;
        hand.huapai_table[TILE_MEI + i] = seen;
        if (seen) hand.huapai.emplace_back(TILE_MEI + i);
    }
    hand.SetQuanfeng(in.prevailing);
    hand.SetMenfeng(in.seat_wind);
    hand.SetZimo(in.self_draw);
    hand.SetJuezhang(in.fourth_tile);
    hand.SetHaidi(in.last_wall_tile);
    hand.SetGang(in.kong);
    return true;
}
}

extern "C" int gbmj_score_hand(const gbmj_hand *input, gbmj_score *output) {
    if (!input || !output || !input->last) return -1;
    try {
        int fulu_copies[35];
        if (!validate_hand(*input, fulu_copies)) return -1;
        *output = {};
        if ((candidate_waits_mask(input->counts, input->meld_count) & bit(input->last)) == 0) {
            return 0;
        }
        mahjong::Handtiles hand;
        if (!build_hand(*input, hand)) return -1;
        mahjong::Fan fan;
        if (!fan.JudgeHu(hand)) return 0;
        fan.CountFan(hand);
        output->total = fan.tot_fan_res;
        static_assert(mahjong::FAN_SIZE == 83, "update the fan ABI before changing engine");
        for (int id = 1; id < mahjong::FAN_SIZE; ++id) {
            auto n = fan.fan_table_res[id].size();
            if (n > UINT8_MAX) return -2;
            output->occurrences[id] = static_cast<uint8_t>(n);
            output->points[id] = static_cast<uint8_t>(mahjong::FAN_SCORE[id]);
        }
        return 0;
    } catch (...) { return -2; }
}

extern "C" int gbmj_waits(const gbmj_hand *input, uint64_t *tiles) {
    if (!input || !tiles || input->last) return -1;
    try {
        int fulu_copies[35];
        if (!validate_hand(*input, fulu_copies)) return -1;
        *tiles = 0;
        uint64_t candidates = candidate_waits_mask(input->counts, input->meld_count);
        for (int id = 1; id <= 34; ++id) {
            if ((candidates & bit(id)) && input->counts[id - 1] + fulu_copies[id] >= 4) {
                candidates &= ~bit(id);
            }
        }
        if (!candidates) return 0;
        mahjong::Handtiles hand;
        if (!build_hand(*input, hand)) return -1;
        mahjong::Fan fan;
        for (int id = 1; id <= 34; ++id) {
            if ((candidates & bit(id)) == 0) continue;
            hand.SetTile(Tile(id));
            if (fan.JudgeHu(hand)) *tiles |= bit(id);
        }
        return 0;
    } catch (...) { return -2; }
}

extern "C" int gbmj_meld_options(const uint8_t counts[34], uint64_t pungs, uint8_t offered,
                                  uint8_t may_chi, gbmj_options *output) {
    if (!counts || !output || offered > 34 || may_chi > 1 || (pungs >> 34)) return -1;
    *output = {};
    for (int id = 1; id <= 34; ++id) {
        const int n = counts[id - 1];
        const bool pung = (pungs & bit(id)) != 0;
        if (n + (pung ? 3 : 0) + (id == offered) > 4) return -1;
        if (!offered) {
            if (n) output->discard |= bit(id);
            if (n == 4) output->closed_kong |= bit(id);
            if (pung && n) output->added_kong |= bit(id);
        } else if (id == offered) {
            if (n >= 2) output->peng = bit(id);
            if (n == 3) output->open_kong = bit(id);
        }
    }
    if (offered && offered <= 27 && may_chi) {
        const int first = (offered - 1) / 9 * 9 + 1;
        for (int mid = first + 1; mid <= first + 7; ++mid) {
            if (offered < mid - 1 || offered > mid + 1) continue;
            bool available = true;
            for (int id = mid - 1; id <= mid + 1; ++id)
                if (id != offered && !counts[id - 1]) available = false;
            if (available) output->chi |= bit(mid);
        }
    }
    return 0;
}

#include "rule_engine.h"
#include "fan.h"
#include <algorithm>

namespace {
using namespace mahjong;

bool build_hand(const gbmj_hand &in, Handtiles &hand) {
    if (in.meld_count > 4 || in.last > 34 ||
        in.prevailing < TILE_E || in.prevailing > TILE_N ||
        in.seat_wind < TILE_E || in.seat_wind > TILE_N ||
        in.self_draw > 1 || in.fourth_tile > 1 || in.last_wall_tile > 1 || in.kong > 1) {
        return false;
    }
    int copies[35] = {};
    for (int i = 0; i < in.meld_count; ++i) {
        const gbmj_meld &m = in.melds[i];
        if (!m.tile || m.tile > 34) return false;
        const Tile tile(m.tile);
        int type;
        switch (m.kind) {
        case 3:
            if (!tile.IsShu() || tile.Rank() < 2 || tile.Rank() > 8) return false;
            type = PACK_TYPE_SHUNZI;
            break;
        case 4: type = PACK_TYPE_KEZI; break;
        case 5: case 6: case 7: type = PACK_TYPE_GANG; break;
        default: return false;
        }
        if (m.kind == 6 ? m.offer != 0 :
            m.kind == 7 ? m.offer < 5 || m.offer > 7 : m.offer < 1 || m.offer > 3) return false;
        hand.fulu.emplace_back(type, tile, 0, m.offer);
        for (Tile t : hand.fulu.back().GetAllTile()) {
            ++copies[t.GetId()];
            ++hand.fulu_table[t.GetId()];
        }
    }
    for (int id = 1; id <= 34; ++id) {
        int count = in.counts[id - 1];
        if (count + copies[id] + (in.last == id) > 4) return false;
        hand.lipai.insert(hand.lipai.end(), count, Tile(id));
        hand.lipai_table[id] = count;
    }
    if (hand.lipai.size() + hand.fulu.size() * 3 != 13) return false;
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
    if (in.last && in.fourth_tile && hand.LipaiTileCount(in.last) > 1) return false;
    if (in.kong && in.self_draw && std::none_of(hand.fulu.begin(), hand.fulu.end(),
            [](const Pack &p){ return p.IsGang(); })) return false;
    if (in.kong && !in.self_draw && (in.last_wall_tile || hand.HandTileCount(in.last) > 1)) return false;
    return true;
}
uint64_t bit(int id) { return UINT64_C(1) << (id - 1); }
}

extern "C" int gbmj_score_hand(const gbmj_hand *input, gbmj_score *output) {
    if (!input || !output || !input->last) return -1;
    try {
        mahjong::Handtiles hand;
        if (!build_hand(*input, hand)) return -1;
        *output = {};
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
        mahjong::Handtiles hand;
        if (!build_hand(*input, hand)) return -1;
        *tiles = 0;
        mahjong::Fan fan;
        for (auto tile : fan.CalcTing(hand)) {
            if (tile.GetId() >= 1 && tile.GetId() <= 34) *tiles |= bit(tile.GetId());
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

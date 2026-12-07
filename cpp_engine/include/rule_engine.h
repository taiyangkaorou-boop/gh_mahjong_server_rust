#ifndef GBMJ_RULE_ENGINE_H
#define GBMJ_RULE_ENGINE_H
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* Tile IDs follow the pinned engine (1..34). Flowers use a separate bitset. */
typedef struct {
    uint8_t kind, tile, offer;
} gbmj_meld;

typedef struct {
    uint8_t counts[34]; /* standing tiles only, excludes the winning tile */
    gbmj_meld melds[4];
    uint8_t meld_count, last, flowers, prevailing, seat_wind;
    uint8_t self_draw, fourth_tile, last_wall_tile, kong;
} gbmj_hand;

typedef struct {
    int32_t total;
    uint8_t occurrences[83]; /* index 0 unused, 81 flowers, 82 mixed kongs */
    uint8_t points[83];
} gbmj_score;

/* Return 0 on success, -1 on invalid input, -2 on an internal engine error.
   A valid hand that does not win returns a zero score. No retained pointers. */
int gbmj_score_hand(const gbmj_hand *input, gbmj_score *output);
int gbmj_waits(const gbmj_hand *input, uint64_t *tiles);

/* Bit i denotes tile ID i+1, including chi middles. */
typedef struct {
    uint64_t discard, chi, peng, open_kong, closed_kong, added_kong;
} gbmj_options;
int gbmj_meld_options(const uint8_t counts[34], uint64_t pungs, uint8_t offered,
                      uint8_t may_chi, gbmj_options *output);
#ifdef __cplusplus
}
#endif
#endif

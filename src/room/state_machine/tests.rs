use super::*;
use rand::{SeedableRng, rngs::StdRng};

fn tile(id: u8) -> Tile {
    Tile::from_id(id).unwrap()
}
fn deal() -> (Game, Vec<SeatFrame>, Instant) {
    let now = Instant::now();
    let wall = Game::shuffled_wall(&mut StdRng::seed_from_u64(390));
    let (game, frames) =
        Game::deal(wall, now, Duration::from_secs(10), Duration::from_secs(20)).unwrap();
    (game, frames, now)
}
#[test]
fn public_board_hides_every_concealed_kong_while_the_player_keeps_their_own() {
    let (mut game, _, _) = deal();
    for seat in 0..4 {
        game.players[seat].melds = vec![Meld {
            kind: ActGangAn,
            tile: tile(1 + seat as u8),
            offer: 0,
        }];
    }
    let public = game.public_board().unwrap();
    assert!(public.seats.iter().all(|p| p.melds[0].tiles.is_empty()));
    for seat in 0..4 {
        let personal = game.seat_views(Some(seat)).unwrap();
        assert_eq!(personal[seat].melds[0].tiles.len(), 4);
        assert!(
            personal
                .iter()
                .enumerate()
                .all(|(i, p)| i == seat || p.melds[0].tiles.is_empty())
        );
    }
}

#[test]
fn prevailing_wind_in_deals_and_reconnect_snapshots() {
    let now = Instant::now();
    for wind in 0..=4 {
        let result = Game::deal_round(
            Game::shuffled_wall(&mut rand::rng()),
            now,
            Duration::from_secs(10),
            Duration::from_secs(20),
            wind * 4 + 1,
        );
        if wind == 4 {
            assert!(result.is_err());
            continue;
        }
        let (game, frames) = result.unwrap();
        for (seat, f) in frames.iter().take(4).enumerate() {
            let deal = f.envelope.decode_body::<S2cDeal>().unwrap();
            assert_eq!(deal.wind, 0x41 + u32::from(wind));
            assert_eq!(game.snapshot(seat, now).unwrap().wind, deal.wind);
        }
    }
}

#[test]
fn deal_hides_other_hands_and_rejects_duplicate_or_old_actions() {
    let (mut game, frames, now) = deal();
    for (seat, frame) in frames.iter().take(4).enumerate() {
        let env = &frame.envelope;
        assert_eq!(env.cmd, Cmd::S2cDeal as i32);
        let hand = env.decode_body::<S2cDeal>().unwrap();
        assert_eq!(hand.seat, seat as u32);
        assert_eq!(hand.hand.len(), if seat == 0 { 14 } else { 13 });
        let snap = game.snapshot(seat, now).unwrap();
        assert_eq!(snap.hand, hand.hand);
        assert!(snap.seats.iter().all(|s| s.hand_count >= 13));
    }
    let disc = game.action(ActDiscard, game.drawn, None);
    assert!(game.apply(1, disc, now).is_err());
    game.apply(0, disc, now).unwrap();
    assert!(game.apply(0, disc, now).is_err());
    let pass = game.action(ActPass, None, None);
    game.apply(1, pass, now).unwrap();
    assert!(game.apply(1, pass, now).is_err());
    game.apply(2, pass, now).unwrap();
    let draws = game.apply(3, pass, now).unwrap();
    for f in draws {
        let e = f.envelope.decode_body::<S2cGameEvent>().unwrap();
        if e.r#type == ActDraw as i32 {
            assert_eq!(e.tile != 0, f.seat == 1);
        }
    }
}
#[test]
fn single_wait_uses_thirteen_plus_external_discard_and_fourteen_on_self_draw() {
    let (mut game, _, now) = deal();
    let standing = [1, 2, 3, 1, 2, 3, 1, 2, 3, 4, 5, 6, 28].map(tile);
    game.players[1] = Player {
        hand: standing.to_vec(),
        ..Default::default()
    };
    game.players[0].discards = vec![tile(28)];
    game.window(Phase::Response, 0, Some(tile(28)), now);
    let ron = game.count_fan(1).unwrap();
    assert!(ron.can_win());
    assert_eq!(game.players[1].hand.len(), 13);
    game.players[1].hand.push(tile(28));
    game.drawn = Some(tile(28));
    game.window(Phase::SelfAct, 1, None, now);
    assert!(game.count_fan(1).unwrap().can_win());
}
#[test]
fn snapshot_masks_concealed_kongs_and_illegal_sync_seat() {
    let (mut g, _, t) = deal();
    g.players[2].melds.push(Meld {
        kind: ActGangAn,
        tile: tile(2),
        offer: 0,
    });
    assert!(g.snapshot(1, t).unwrap().seats[2].melds[0].tiles.is_empty());
    assert_eq!(
        g.snapshot(2, t).unwrap().seats[2].melds[0].tiles,
        vec![0x12; 4]
    );
    assert!(g.snapshot(4, t).is_err());
}
#[test]
fn hosted_table_finishes_with_balanced_scores_and_private_draws() {
    let (mut g, _, t) = deal();
    assert!(
        g.tick([false; 4], t + Duration::from_secs(29))
            .unwrap()
            .is_empty()
    );
    assert!(
        !g.tick([false; 4], t + Duration::from_secs(30))
            .unwrap()
            .is_empty()
    );
    for _ in 0..300 {
        if g.settlement.is_some() {
            break;
        }
        g.tick([true; 4], t + Duration::from_secs(31)).unwrap();
    }
    let result = g.settlement.unwrap();
    assert_eq!(result.hu_kind, 0);
    assert_eq!(result.scores, [0; 4]);
    assert_eq!(result.hands.iter().filter(|&&v| v == 255).count(), 4);
}
#[test]
fn invalid_wall_is_rejected_before_dealing() {
    assert!(
        Game::deal(
            vec![tile(1); 144],
            Instant::now(),
            Duration::ZERO,
            Duration::ZERO
        )
        .is_err()
    );
}

#[test]
fn robbing_added_kong_resolves_nearest_hu_before_the_replacement_draw() {
    let (mut g, _, now) = deal();
    let win = tile(28);
    g.players[0].melds = vec![Meld {
        kind: ActPeng,
        tile: win,
        offer: 1,
    }];
    g.players[0].hand = [1, 2, 3, 4, 5, 6, 7, 8, 9, 28, 29].map(tile).to_vec();
    g.drawn = Some(tile(29));
    for seat in [1, 3] {
        g.players[seat] = Player {
            hand: [1, 9, 10, 18, 19, 27, 29, 30, 31, 32, 33, 34, 34]
                .map(tile)
                .to_vec(),
            ..Default::default()
        };
    }
    let initial = g.wall.len();
    let kong = g.action(ActGangJia, Some(win), None);
    g.apply(0, kong, now).unwrap();
    assert_eq!(g.phase(), Phase::RobKong as u32);
    let hu = g.action(ActHu, None, None);
    let pass = g.action(ActPass, None, None);
    g.apply(3, hu, now).unwrap();
    g.apply(2, pass, now).unwrap();
    g.apply(1, hu, now).unwrap();
    let result = g.settlement.unwrap();
    assert_eq!((result.hu_kind, result.winner, result.discarder), (3, 1, 0));
    assert_eq!(result.scores.iter().sum::<i32>(), 0);
    assert_eq!(g.wall.len(), initial);
    assert_eq!(g.players[0].melds[0].kind, ActPeng);
}

#[test]
fn wrong_hu_is_settled_once_and_the_last_flower_ends_the_game() {
    let (mut g, _, now) = deal();
    g.players[0] = Player {
        hand: [1, 2, 4, 5, 7, 8, 10, 12, 15, 19, 22, 25, 28, 31]
            .map(tile)
            .to_vec(),
        ..Default::default()
    };
    g.drawn = Some(tile(31));
    let hu = g.action(ActHu, None, None);
    g.apply(0, hu, now).unwrap();
    assert_eq!(g.settlement.as_ref().unwrap().scores, [-30, 10, 10, 10]);
    assert!(g.apply(0, hu, now).is_err());
    let (mut g, _, now) = deal();
    g.wall = [tile(35)].into();
    let mut events = Vec::new();
    g.draw(1, false, now, &mut events);
    assert_eq!(g.settlement.unwrap().hu_kind, 0);
    assert!(
        events
            .iter()
            .all(|f| f.envelope.cmd == Cmd::S2cSettle as i32)
    );
}

#[test]
fn fourth_tile_counts_only_copies_visible_before_the_discard() {
    let (mut game, _, now) = deal();
    let win = tile(5);
    game.players = Default::default();
    game.players[1].hand = [1, 2, 3, 1, 2, 3, 1, 2, 3, 4, 6, 28, 28].map(tile).to_vec();
    game.players[2].discards = vec![win; 2];
    game.players[0].discards.push(win);
    game.window(Phase::Response, 0, Some(win), now);
    let third = game.count_fan(1).unwrap();
    assert!(third.can_win());
    assert!(!third.fans.iter().any(|f| f.id == 58));
    game.players[2].discards.push(win);
    let fourth = game.count_fan(1).unwrap();
    assert!(fourth.fans.iter().any(|f| f.id == 58 && f.score == 4));
    assert_eq!(fourth.total, third.total + 4);
}

#[test]
fn concealed_kong_records_the_chosen_quad_only_for_its_seats_replay() {
    let (mut game, _, now) = deal();
    game.players[0].hand = [1, 1, 1, 1, 2, 2, 2, 2, 3, 4, 5, 6, 7, 8]
        .map(tile)
        .to_vec();
    game.drawn = Some(tile(8));
    game.wall = [tile(9)].into();
    let chosen = tile(2);
    let action = game.action(ActGangAn, Some(chosen), None);
    let frames = game.apply(0, action, now).unwrap();
    assert_eq!(frames.len(), 8);
    for frame in &frames {
        let event = frame.envelope.decode_body::<S2cGameEvent>().unwrap();
        if event.r#type == ActGangAn as i32 {
            assert_eq!(event.tile, 0);
            assert!(event.tiles.is_empty());
            assert_eq!(frame.replay_tile, (frame.seat == 0).then_some(chosen));
        } else {
            assert_eq!(event.r#type, ActDraw as i32);
            assert_eq!(
                event.tile,
                if frame.seat == 0 {
                    tile(9).wire().into()
                } else {
                    0
                }
            );
            assert_eq!(frame.replay_tile, None);
        }
    }
    assert!(game.players[0].hand.contains(&tile(1)));
    assert!(!game.players[0].hand.contains(&chosen));
}

#[test]
fn another_seats_opening_flower_preserves_bankers_draw_and_hosted_discard() {
    for banker_draws_flower in [false, true] {
        let mut wall = Game::shuffled_wall(&mut StdRng::seed_from_u64(1));
        wall.sort_unstable();
        wall.swap(1, 136); // 第一轮南家收花牌。
        wall.swap(143, 64);
        wall.swap(142, 69);
        if banker_draws_flower {
            wall.swap(52, 137);
        }
        let expected = if banker_draws_flower {
            wall[143]
        } else {
            wall[52]
        };
        let now = Instant::now();
        let (mut game, frames) =
            Game::deal(wall, now, Duration::from_secs(10), Duration::ZERO).unwrap();
        assert_eq!(frames[0].replay_tile, Some(expected));
        assert!(frames[1..].iter().all(|frame| frame.replay_tile.is_none()));
        assert_eq!(game.players[1].flowers.len(), 1);
        assert_eq!(
            game.snapshot(0, now).unwrap().drawn_tile,
            u32::from(expected.wire())
        );
        assert_eq!(game.snapshot(1, now).unwrap().drawn_tile, 0);
        game.tick([true, false, false, false], now).unwrap();
        assert_eq!(game.players[0].discards, [expected]);
    }
}

#[test]
fn unplayable_responders_preserve_claims_and_rob_kong_hu() {
    let (mut game, _, now) = deal();
    game.players[1].hand = [1, 3, 5, 7, 9, 10, 12, 14, 16, 18, 28, 29, 30]
        .map(tile)
        .to_vec();
    game.players[2].hand = [1, 1, 5, 7, 9, 10, 12, 14, 16, 18, 28, 29, 30]
        .map(tile)
        .to_vec();
    game.players[3].hand = [2, 3, 5, 7, 9, 10, 12, 14, 16, 18, 28, 29, 30]
        .map(tile)
        .to_vec();
    game.window(Phase::Response, 0, Some(tile(1)), now);
    // seat 1 cannot chi 1 with 1,3; seat 2 can peng; seat 3 can neither peng nor chi (not next seat).
    assert!(game.has_playable_claim(2).unwrap());
    assert!(!game.has_playable_claim(1).unwrap());
    assert!(!game.has_playable_claim(3).unwrap());
    assert_eq!(game.unplayable_responders().unwrap(), vec![1, 3]);
    // Empty wall disables melds, leaving only valid hu.
    game.wall.clear();
    assert_eq!(game.unplayable_responders().unwrap(), vec![1, 2, 3]);
    // RobKong cannot happen with an empty wall (and C++ rejects kong + last_wall_tile together).
    game.wall.push_back(tile(9));
    // RobKong allows only valid hu; seat 1 must not hold a copy of the robbed tile.
    game.players[1].hand = [1, 2, 3, 1, 2, 3, 1, 2, 3, 4, 5, 6, 28].map(tile).to_vec();
    game.window(Phase::RobKong, 0, Some(tile(29)), now);
    assert!(!game.has_playable_claim(1).unwrap());
    game.players[1].hand = [1, 9, 10, 18, 19, 27, 29, 30, 31, 32, 33, 34, 34]
        .map(tile)
        .to_vec();
    game.players[2].hand = [1, 3, 5, 7, 9, 10, 12, 14, 16, 18, 29, 30, 31]
        .map(tile)
        .to_vec();
    game.players[3].hand = [2, 3, 5, 7, 9, 10, 12, 14, 16, 18, 29, 30, 31]
        .map(tile)
        .to_vec();
    game.window(Phase::RobKong, 0, Some(tile(28)), now);
    assert!(game.has_playable_claim(1).unwrap());
    assert_eq!(game.unplayable_responders().unwrap(), vec![2, 3]);
    // apply_mut matches apply.
    let mut draft = game.clone();
    let pass = game.action(ActPass, None, None);
    let expected = game.apply(2, pass, now).unwrap();
    let actual = draft.apply_mut(2, pass, now).unwrap();
    assert_eq!(expected.len(), actual.len());
    assert_eq!(game.unplayable_responders().unwrap(), vec![3]);
    assert_eq!(draft.unplayable_responders().unwrap(), vec![3]);
}

#[test]
fn custom_min_fan_no_flowers_and_forbid_false_hu_rules() {
    let now = Instant::now();
    // No flowers: 136-tile wall deals cleanly with zero flowers and 83 tiles left.
    let no_flower_wall = Game::shuffled_wall_with_flowers(&mut StdRng::seed_from_u64(19), false);
    let (mut g, frames) = Game::deal_with_rules(
        no_flower_wall.clone(),
        now,
        Duration::from_secs(20),
        Duration::from_secs(60),
        1,
        GameRules {
            min_fan: 1,
            has_flowers: false,
            is_false_hu_allowed: false,
        },
    )
    .unwrap();
    assert!(frames.iter().all(|f| f.envelope.cmd == Cmd::S2cDeal as i32));
    assert_eq!(g.wall.len(), 83);
    assert!(g.players.iter().all(|p| p.flowers.is_empty()));

    // Reject 144-tile wall or any flower tile when has_flowers == false.
    assert!(
        Game::deal_with_rules(
            Game::shuffled_wall(&mut StdRng::seed_from_u64(19)),
            now,
            Duration::from_secs(20),
            Duration::from_secs(60),
            1,
            GameRules {
                has_flowers: false,
                ..Default::default()
            },
        )
        .is_err()
    );
    let mut poisoned = no_flower_wall;
    poisoned[0] = tile(35);
    assert!(
        Game::deal_with_rules(
            poisoned,
            now,
            Duration::from_secs(20),
            Duration::from_secs(60),
            1,
            GameRules {
                has_flowers: false,
                ..Default::default()
            },
        )
        .is_err()
    );

    // Forbid false hu: invalid ActHu in SelfAct is rejected without ending the game.
    let turn = g.turn();
    assert!(g.apply(0, g.action(ActHu, None, None), now).is_err());
    assert_eq!(g.turn(), turn);
    assert!(g.settlement.is_none());

    // Low-fan winning hand (2-fan south pung only) wins when min_fan <= 2, rejected at min_fan = 8.
    let standing = [29, 29, 29, 1, 2, 3, 10, 11, 12, 23, 24, 25, 7].map(tile);
    g.players[0].hand = standing.to_vec();
    g.players[0].hand.push(tile(7));
    g.drawn = Some(tile(7));
    g.window(Phase::SelfAct, 0, None, now);
    g.rules.min_fan = 8;
    assert!(g.apply(0, g.action(ActHu, None, None), now).is_err());
    assert!(g.settlement.is_none());
    g.rules.min_fan = 2;
    g.apply(0, g.action(ActHu, None, None), now).unwrap();
    assert_eq!(g.settlement.as_ref().unwrap().hu_kind, 1);

    // Even at min_fan == 0, non-winning hand is still rejected.
    let (mut non_win, _) = Game::deal_with_rules(
        Game::shuffled_wall(&mut StdRng::seed_from_u64(390)),
        now,
        Duration::from_secs(20),
        Duration::from_secs(60),
        1,
        GameRules {
            min_fan: 0,
            has_flowers: true,
            is_false_hu_allowed: false,
        },
    )
    .unwrap();
    non_win.players[0].hand = [1, 3, 5, 7, 9, 10, 12, 14, 16, 18, 28, 29, 30, 31]
        .map(tile)
        .to_vec();
    non_win.drawn = Some(tile(31));
    assert!(non_win.apply(0, non_win.action(ActHu, None, None), now).is_err());
}

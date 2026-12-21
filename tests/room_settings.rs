//! 集成测试：通过公开 crate API 验证建房设置协议、全部国标规则选项与实际牌局行为。
mod common;

use gh_mahjong_server_rust::{
    ffi::HandContext,
    proto::{
        ActionType, C2sAction, C2sRoomCreate, ChatPolicy, ClockPreset, Code, FalseHuPolicy,
        FlowerPolicy, HintsPolicy, RoomGameMode, RoomSettings, S2cDeal, SeatOrderPolicy,
        SeatRotationPolicy, WatchPolicy,
    },
    room::{
        settings::RoomConfig,
        state_machine::{Game, GameRules, WALL_TILES_NO_FLOWERS, WALL_TILES_WITH_FLOWERS},
    },
};
use std::time::{Duration, Instant};

#[test]
fn room_settings_round_trip_through_protobuf_envelope_and_validate_modes() {
    for (preset, turn, extra, mode, hands) in [
        (ClockPreset::Standard, 20, 60, RoomGameMode::Single, 1),
        (ClockPreset::NoReserve, 20, 0, RoomGameMode::East, 4),
        (ClockPreset::Fast, 5, 60, RoomGameMode::South, 8),
        (ClockPreset::Long, 200, 200, RoomGameMode::Full, 16),
    ] {
        let req = common::round_trip_create(&C2sRoomCreate {
            settings: Some(RoomSettings {
                clock_preset: preset.into(),
                game_mode: mode.into(),
                ..Default::default()
            }),
            ..Default::default()
        });
        let cfg = RoomConfig::from_create(&req).unwrap();
        assert_eq!(cfg.clock_preset, preset);
        assert_eq!((cfg.turn_sec, cfg.extra_sec), (turn, extra));
        assert_eq!(cfg.game_mode, mode);
        assert_eq!(cfg.total_hands(), hands);
        assert_eq!(cfg.is_series(), hands > 1);
        assert_eq!(cfg.is_sixteen(), hands == 16);
    }

    for (turn, extra) in [(5, 0), (12, 90), (3_600, 86_400)] {
        let req = common::round_trip_create(&C2sRoomCreate {
            settings: Some(RoomSettings {
                clock_preset: ClockPreset::Custom.into(),
                turn_sec: turn,
                extra_sec: extra,
                game_mode: RoomGameMode::East.into(),
                ..Default::default()
            }),
            ..Default::default()
        });
        let cfg = RoomConfig::from_create(&req).unwrap();
        assert_eq!(cfg.clock_preset, ClockPreset::Custom);
        assert_eq!((cfg.turn_sec, cfg.extra_sec), (turn, extra));
    }

    for (turn, extra) in [(4, 0), (0, 60), (4, 60)] {
        let req = common::round_trip_create(&C2sRoomCreate {
            settings: Some(RoomSettings {
                clock_preset: ClockPreset::Custom.into(),
                turn_sec: turn,
                extra_sec: extra,
                game_mode: RoomGameMode::Single.into(),
                ..Default::default()
            }),
            ..Default::default()
        });
        assert_eq!(RoomConfig::from_create(&req), Err(Code::BadAction));
    }
}

#[test]
fn resolved_clock_presets_and_custom_zero_reserve_drive_game_clock() {
    let now = Instant::now();
    let wall = common::seeded_wall(42, true);

    let no_reserve = RoomConfig::from_create(&C2sRoomCreate {
        settings: Some(RoomSettings {
            clock_preset: ClockPreset::NoReserve.into(),
            ..Default::default()
        }),
        ..Default::default()
    })
    .unwrap();
    let (mut game, frames) =
        Game::deal(wall.clone(), now, no_reserve.free(), no_reserve.reserve()).unwrap();
    let deal = frames[0].envelope.decode_body::<S2cDeal>().unwrap();
    assert_eq!(deal.turn_ms, 20_000);
    assert_eq!(deal.extra_left_ms, [0; 4]);
    assert_eq!(deal.wait_ms, 20_000);
    let turn = game.turn();
    assert!(
        game.tick([false; 4], now + Duration::from_secs(19))
            .unwrap()
            .is_empty()
    );
    assert_eq!(game.turn(), turn);
    assert!(
        !game
            .tick([false; 4], now + Duration::from_secs(20))
            .unwrap()
            .is_empty()
    );
    assert_ne!(game.turn(), turn);

    let fast = RoomConfig::from_create(&C2sRoomCreate {
        settings: Some(RoomSettings {
            clock_preset: ClockPreset::Fast.into(),
            ..Default::default()
        }),
        ..Default::default()
    })
    .unwrap();
    let (mut game, frames) = Game::deal(wall.clone(), now, fast.free(), fast.reserve()).unwrap();
    let deal = frames[0].envelope.decode_body::<S2cDeal>().unwrap();
    assert_eq!(deal.turn_ms, 5_000);
    assert_eq!(deal.extra_left_ms, [60_000; 4]);
    assert_eq!(deal.wait_ms, 65_000);
    let discard = game
        .legal_actions(0)
        .unwrap()
        .into_iter()
        .find(|a| a.r#type == ActionType::ActDiscard as i32)
        .unwrap();
    game.apply(
        0,
        C2sAction {
            turn_id: game.turn(),
            ..discard
        },
        now + Duration::from_secs(15),
    )
    .unwrap();
    let snap = game.snapshot(0, now + Duration::from_secs(15)).unwrap();
    assert_eq!(snap.extra_left_ms, [50_000, 60_000, 60_000, 60_000]);

    let long = RoomConfig::from_create(&C2sRoomCreate {
        settings: Some(RoomSettings {
            clock_preset: ClockPreset::Long.into(),
            ..Default::default()
        }),
        ..Default::default()
    })
    .unwrap();
    let (_, frames) = Game::deal(wall.clone(), now, long.free(), long.reserve()).unwrap();
    let deal = frames[0].envelope.decode_body::<S2cDeal>().unwrap();
    assert_eq!(deal.turn_ms, 200_000);
    assert_eq!(deal.extra_left_ms, [200_000; 4]);
    assert_eq!(deal.wait_ms, 400_000);

    let custom = RoomConfig::from_create(&C2sRoomCreate {
        settings: Some(RoomSettings {
            clock_preset: ClockPreset::Custom.into(),
            turn_sec: 5,
            extra_sec: 0,
            ..Default::default()
        }),
        ..Default::default()
    })
    .unwrap();
    let (mut game, frames) = Game::deal(wall, now, custom.free(), custom.reserve()).unwrap();
    let deal = frames[0].envelope.decode_body::<S2cDeal>().unwrap();
    assert_eq!(deal.turn_ms, 5_000);
    assert_eq!(deal.extra_left_ms, [0; 4]);
    assert_eq!(deal.wait_ms, 5_000);
    assert!(
        game.tick([false; 4], now + Duration::from_secs(4))
            .unwrap()
            .is_empty()
    );
    assert!(
        !game
            .tick([false; 4], now + Duration::from_secs(5))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn extended_mcr_options_integrate_with_cpp_scoring_and_game_rules() {
    let req = common::round_trip_create(&C2sRoomCreate {
        settings: Some(RoomSettings {
            game_mode: RoomGameMode::South.into(),
            min_fan: Some(6),
            hints_policy: HintsPolicy::Disabled.into(),
            watch_policy: WatchPolicy::DelayedOnly.into(),
            seat_order: SeatOrderPolicy::Random.into(),
            seat_rotation: SeatRotationPolicy::Fixed.into(),
            chat_policy: ChatPolicy::MuteInPlay.into(),
            flower_policy: FlowerPolicy::NoFlowers.into(),
            false_hu_policy: FalseHuPolicy::Forbid.into(),
            allow_bots: Some(false),
            friends_only: true,
            ..Default::default()
        }),
        password: "table-pass".into(),
        ..Default::default()
    });
    let cfg = RoomConfig::from_create(&req).unwrap();
    assert_eq!(cfg.min_fan, 6);
    assert!(!cfg.is_hints_enabled());
    assert_eq!(cfg.watch_policy, WatchPolicy::DelayedOnly);
    assert!(cfg.is_random_seats());
    assert!(cfg.is_fixed_seat_rotation());
    assert_eq!(cfg.chat_policy, ChatPolicy::MuteInPlay);
    assert!(!cfg.has_flowers());
    assert!(!cfg.is_false_hu_allowed());
    assert!(!cfg.is_bots_allowed);
    assert!(cfg.is_friends_only);
    assert!(cfg.has_password());
    assert!(cfg.verify_password("table-pass"));
    assert!(!cfg.verify_password("bad-pass"));

    let (standing, melds, flowers, win) = common::low_fan_6_hand();
    let score = HandContext {
        standing: &standing,
        melds: &melds,
        flowers: &flowers,
        seat: 0,
        prevailing: 1,
        self_draw: false,
        fourth_tile: false,
        last_wall_tile: false,
        kong: false,
    }
    .score(win)
    .unwrap();
    assert_eq!(score.non_flower_fan(), 6);
    assert_eq!(score.total, 14);
    assert!(!score.can_win());
    assert!(score.can_win_with_min_fan(cfg.min_fan));
    assert!(!score.can_win_with_min_fan(7));

    let now = Instant::now();
    let no_flower_wall = common::seeded_wall(101, false);
    assert_eq!(no_flower_wall.len(), WALL_TILES_NO_FLOWERS);
    let (mut game, _frames) = Game::deal_with_rules(
        no_flower_wall,
        now,
        cfg.free(),
        cfg.reserve(),
        1,
        cfg.game_rules(),
    )
    .unwrap();
    let snap = game.snapshot(0, now).unwrap();
    assert_eq!(snap.wall_left, 83);
    assert!(snap.seats.iter().all(|s| s.flowers.is_empty()));
    assert!(
        game.apply(
            0,
            C2sAction {
                turn_id: game.turn(),
                r#type: ActionType::ActHu as i32,
                ..Default::default()
            },
            now,
        )
        .is_err()
    );
    assert!(game.settlement.is_none());

    let flower_wall = common::seeded_wall(101, true);
    assert_eq!(flower_wall.len(), WALL_TILES_WITH_FLOWERS);
    assert!(
        Game::deal_with_rules(
            flower_wall,
            now,
            cfg.free(),
            cfg.reserve(),
            1,
            GameRules {
                has_flowers: false,
                ..Default::default()
            },
        )
        .is_err()
    );
}

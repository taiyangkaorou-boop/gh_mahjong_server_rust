# 2026-12-07 服务端验证记录

在 Windows x86-64 上使用 Rust 1.100.1、LLVM-MinGW 和独立的 PostgreSQL 17.6 实例。兼容性基线为 Go 服务 v0.0.2（`b6b7f38`）及其固定的 C++ 规则引擎（`ace2c52`）。

| 检查 | 结果 |
| --- | --- |
| Rust 格式、全目标编译和 Clippy | `cargo fmt --all -- --check`、`cargo check --locked --all-targets`、`cargo clippy --locked --all-targets -- -D warnings` 通过 |
| Rust 测试 | 31 项单元测试、3 项 PostgreSQL 或网络集成测试通过，零跳过 |
| 上游规则 | 将固定版本的上游 `unit_test.cpp` 与本仓库的规则库一起编译。198 个案例执行完毕，无失败标记 |
| 协议对照 | 原文件内的 112 项消息字段和枚举值全部保留，包括字段类型、序号和枚举编号 |
| Windows 发布版 | `cargo build --locked --release` 通过，启动后 `GET /healthz` 返回 HTTP 200 和 `ok` |

## 并发实测

1,024 个真实 WebSocket 客户端完成注册、登录后同时进入匹配。在本机回环网络上组成 256 桌。客户端根据旧版可见的发牌和摸牌事件出牌，对其他玩家的弃牌选择过。256 桌全部正常流局，四家得分均为零。服务关闭并排空写入队列后，对照本次的 256 个对局编号，PostgreSQL 中有 1,024 份非空的座位回放。

本轮使用 Cargo test 配置。从同时发起匹配到所有客户端收到结算共 19.207 秒，按客户端统计的 P50 为 19.033 秒、P95 为 19.187 秒。计时覆盖整局，不含账号注册和登录准备阶段。这是本机短时结果，长期运行及跨公网延迟仍待实测。

## 通过的测试用例

以下名称可作为 `cargo test` 的过滤条件。三项集成测试的运行方式见 [运行说明](../README.md)。

- `config::tests::configuration_rejects_unknown_fields_and_invalid_limits`
- `ffi::tests::native_api_rejects_null_and_out_of_bounds_melds`
- `ffi::tests::options_obey_suit_edges_and_pung_kong_counts`
- `ffi::tests::reproduces_332_fan_and_eight_flowers`
- `ffi::tests::reproduces_legacy_18_fan`
- `ffi::tests::retains_mixed_kongs_id_82_worth_five`
- `ffi::tests::waits_exclude_flowers_and_wrong_tile_counts_fail`
- `lobby::tests::four_players_match_once_and_receive_private_deals`
- `lobby::tests::old_disconnect_preserves_new_connection_and_queued_users_can_cancel`
- `network::peer::tests::slow_peer_disconnects_without_blocking_other_senders`
- `network::session::tests::rate_limit_refills_twice_per_second_and_caps_bursts`
- `proto::tests::empty_body_decodes_as_default_and_push_seq_is_zero`
- `proto::tests::matches_legacy_chat_frame_in_both_directions`
- `proto::tests::preserves_unknown_command_for_dispatch_and_ignores_unknown_fields`
- `proto::tests::rejects_malformed_envelope_and_truncated_nested_message`
- `room::actor::tests::closing_a_socket_does_not_dismiss_the_room_during_session_replacement`
- `room::actor::tests::occupied_seat_keeps_old_seat_and_owner_leave_removes_spectators`
- `room::bot::tests::isolated_winds_precede_valuable_pairs_and_suited_neighbors`
- `room::priority::tests::hu_beats_melds_and_uses_clockwise_distance_across_seat_zero`
- `room::state_machine::tests::another_seats_opening_flower_preserves_bankers_draw_and_hosted_discard`
- `room::state_machine::tests::deal_hides_other_hands_and_rejects_duplicate_or_old_actions`
- `room::state_machine::tests::fourth_tile_counts_only_copies_visible_before_the_discard`
- `room::state_machine::tests::hosted_table_finishes_with_balanced_scores_and_private_draws`
- `room::state_machine::tests::invalid_wall_is_rejected_before_dealing`
- `room::state_machine::tests::robbing_added_kong_resolves_nearest_hu_before_the_replacement_draw`
- `room::state_machine::tests::single_wait_uses_thirteen_plus_external_discard_and_fourteen_on_self_draw`
- `room::state_machine::tests::snapshot_masks_concealed_kongs_and_illegal_sync_seat`
- `room::state_machine::tests::wrong_hu_is_settled_once_and_the_last_flower_ends_the_game`
- `room::timer::tests::responders_spend_only_their_own_overtime`
- `storage::tests::usernames_are_ascii_and_password_limits_count_bytes`
- `tile::tests::all_42_tiles_round_trip_and_invalid_values_do_not_alias`
- `token_rotation_and_atomic_idempotent_match_writes`
- `concurrent_rooms_play_to_settlement`
- `legacy_room_reconnect_bots_settlement_and_private_replay`

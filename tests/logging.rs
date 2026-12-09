use std::{fs, process::Command};

#[test]
fn failed_start_writes_the_same_fatal_to_console_and_disk_without_config_secrets() {
    let dir = std::env::temp_dir().join(format!("gbmj_startup_{:016x}", rand::random::<u64>()));
    fs::create_dir(&dir).unwrap();
    let path = dir.join("server.toml");
    fs::write(&path, "db_typo = 'credential-must-stay-private'").unwrap();
    let logs = dir.join("logs");
    let result = Command::new(env!("CARGO_BIN_EXE_gh_mahjong_server_rust"))
        .arg(path)
        .env("GBMJ_LOG_DIR", &logs)
        .env("GBMJ_LOG_LEVEL", "fatal")
        .output()
        .unwrap();
    assert!(!result.status.success());
    let stderr = String::from_utf8(result.stderr).unwrap();
    assert!(
        stderr.contains(" FATAL ") && stderr.contains("load server configuration"),
        "{stderr}"
    );
    assert!(!stderr.contains("credential-must-stay-private"));
    let file = fs::read_dir(logs).unwrap().next().unwrap().unwrap().path();
    assert_eq!(fs::read_to_string(file).unwrap(), stderr);
    fs::remove_dir_all(dir).unwrap();
}

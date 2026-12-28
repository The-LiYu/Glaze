use super::*;
use serde_json::json;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::thread;

// ---------------------------------------------------------------------------
// 地址解析
// ---------------------------------------------------------------------------

#[test]
fn parse_address_accepts_dns_ipv4_and_bracketed_ipv6() {
    let dns = parse_address("Play.Example.COM").unwrap();
    assert_eq!(dns.canonical(), "play.example.com:25565");
    assert_eq!(dns.host(), "play.example.com");
    assert_eq!(dns.port(), 25565);

    let v4 = parse_address("127.0.0.1:25566").unwrap();
    assert_eq!(v4.canonical(), "127.0.0.1:25566");
    assert_eq!(v4.host(), "127.0.0.1");
    assert_eq!(v4.port(), 25566);

    let v6 = parse_address("[2001:DB8::1]").unwrap();
    assert_eq!(v6.canonical(), "[2001:db8::1]:25565");
    assert_eq!(v6.host(), "2001:db8::1");
    assert_eq!(v6.port(), 25565);

    let v6_port = parse_address("[::1]:25567").unwrap();
    assert_eq!(v6_port.canonical(), "[::1]:25567");
    assert_eq!(v6_port.host(), "::1");
    assert_eq!(v6_port.port(), 25567);
}

#[test]
fn parse_address_rejects_invalid_or_unsafe_input() {
    for raw in [
        "",
        " ",
        "example.com\n",
        "example.com\t",
        "example com",
        "example.com;calc",
        "example.com&&whoami",
        "example.com|cat",
        "example.com`id`",
        "http://example.com",
        "example.com/path",
        "user@example.com",
        "example.com?x",
        "example.com#x",
        "example.com\\x",
        "example.com:0",
        "example.com:65536",
        "example.com:abc",
        "example.com:",
        "example.com:025565",
        ":25565",
        "example.com:1:2",
        "::1",
        "[::1",
        "[::1]x",
        "[::1]:",
        "[::1]:0",
        "[::1]:99999",
        "[fe80::1%25eth0]",
        "[::1]extra",
        "999.1.1.1",
        "1.2.3.4.5",
        "-bad.example.com",
        "bad-.example.com",
        "bad_host.example.com",
        "example.com.",
        "示例.com",
        "example.com,",
        "example.com=1",
    ] {
        assert!(parse_address(raw).is_err(), "应拒绝地址：{raw:?}");
    }
}

// ---------------------------------------------------------------------------
// 本地收藏存储
// ---------------------------------------------------------------------------

struct StoreFixture {
    base: PathBuf,
    path: PathBuf,
}

impl StoreFixture {
    fn new(tag: &str) -> Self {
        let base = crate::util::temp_test_dir(&format!("servers-{tag}"));
        let state = base.join("state");
        fs::create_dir_all(&state).unwrap();
        let path = state.join("servers.json");
        Self { base, path }
    }

    fn leftovers(&self) -> Vec<String> {
        fs::read_dir(self.path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
            .filter(|name| name != "servers.json")
            .collect()
    }
}

impl Drop for StoreFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

#[test]
fn save_list_and_remove_roundtrip_without_touching_other_files() {
    let fx = StoreFixture::new("roundtrip");
    let mut rename = default_rename;

    let first = save_at(&fx.path, " 主服务器 ", "Play.Example.COM", &mut rename).unwrap();
    assert_eq!(first.name, "主服务器");
    assert_eq!(first.address, "play.example.com:25565");
    assert!(valid_entry_id(&first.id));

    let second = save_at(&fx.path, "IPv6", "[2001:DB8::1]:25570", &mut rename).unwrap();
    assert_eq!(second.address, "[2001:db8::1]:25570");

    let stored = list_at(&fx.path).unwrap();
    assert_eq!(stored.len(), 2);
    assert_eq!(stored[0], first);
    assert_eq!(stored[1], second);
    let raw = fs::read_to_string(&fx.path).unwrap();
    assert!(raw.contains("\"schema\": 1"));
    assert!(!raw.to_ascii_lowercase().contains("token"));

    remove_at(&fx.path, &first.id, &mut rename).unwrap();
    assert_eq!(list_at(&fx.path).unwrap(), vec![second]);
    assert!(remove_at(&fx.path, &first.id, &mut rename).is_err());
    assert!(fx.leftovers().is_empty());
}

#[test]
fn corrupt_or_unknown_servers_file_is_rejected_and_not_overwritten() {
    let fx = StoreFixture::new("corrupt");
    let mut rename = default_rename;
    let id = uuid::Uuid::new_v4().to_string();
    let bodies = [
        "broken json".to_string(),
        r#"{"schema":2,"servers":[]}"#.to_string(),
        r#"{"schema":1,"servers":[],"extra":1}"#.to_string(),
        r#"{"schema":1,"schema":1,"servers":[]}"#.to_string(),
        r#"{"schema":1,"servers":[{"id":"x","name":"a","address":"example.com"}]}"#
            .to_string(),
        format!(
            r#"{{"schema":1,"servers":[{{"id":"{id}","name":"a","address":"example.com"}},{{"id":"{id}","name":"b","address":"example.org"}}]}}"#
        ),
        format!(
            r#"{{"schema":1,"servers":[{{"id":"{id}","name":"a","address":"Example.COM"}}]}}"#
        ),
        format!(
            r#"{{"schema":1,"servers":[{{"id":"{id}","name":"a","address":"example.com:25565","token":"secret"}}]}}"#
        ),
        r#"{"schema":1,"servers":[]} {}"#.to_string(),
    ];
    for body in bodies {
        fs::write(&fx.path, body.as_bytes()).unwrap();
        assert!(list_at(&fx.path).is_err(), "应拒绝：{body}");
        assert!(
            save_at(&fx.path, "新服", "127.0.0.1:25565", &mut rename).is_err(),
            "损坏文件上不应写入：{body}"
        );
        assert_eq!(fs::read(&fx.path).unwrap(), body.as_bytes());
        assert!(fx.leftovers().is_empty(), "不应残留临时文件");
    }

    let oversized = vec![b' '; MAX_SERVERS_FILE_BYTES + 1];
    fs::write(&fx.path, &oversized).unwrap();
    assert!(list_at(&fx.path).is_err());
    assert!(save_at(&fx.path, "新服", "127.0.0.1", &mut rename).is_err());
    assert_eq!(fs::read(&fx.path).unwrap(), oversized);
}

#[test]
fn entry_limit_is_enforced_without_overwriting() {
    let fx = StoreFixture::new("limit");
    let mut rename = default_rename;
    let servers: Vec<ServerEntry> = (0..MAX_SERVERS)
        .map(|_| ServerEntry {
            id: uuid::Uuid::new_v4().to_string(),
            name: "s".into(),
            address: "example.com:25565".into(),
        })
        .collect();
    write_servers_at(&fx.path, &servers, &mut rename).unwrap();
    let before = fs::read(&fx.path).unwrap();
    assert!(save_at(&fx.path, "额外", "127.0.0.1", &mut rename).is_err());
    assert_eq!(fs::read(&fx.path).unwrap(), before);
    assert!(fx.leftovers().is_empty());
}

#[test]
fn hardlinked_servers_file_is_rejected_for_read_and_write() {
    let fx = StoreFixture::new("hardlink");
    let mut rename = default_rename;
    let entry = save_at(&fx.path, "s", "127.0.0.1", &mut rename).unwrap();
    let before = fs::read(&fx.path).unwrap();
    let alias = fx.base.join("alias.json");
    fs::hard_link(&fx.path, &alias).unwrap();

    assert!(list_at(&fx.path).is_err());
    assert!(save_at(&fx.path, "t", "127.0.0.2", &mut rename).is_err());
    assert!(remove_at(&fx.path, &entry.id, &mut rename).is_err());
    assert_eq!(fs::read(&fx.path).unwrap(), before);
    assert_eq!(fs::read(&alias).unwrap(), before);
    assert!(fx.leftovers().is_empty());

    fs::remove_file(&alias).unwrap();
    assert_eq!(list_at(&fx.path).unwrap(), vec![entry]);
}

#[test]
fn failed_atomic_rename_preserves_old_file_and_removes_temp() {
    let fx = StoreFixture::new("rename-fail");
    let mut rename = default_rename;
    let entry = save_at(&fx.path, "s", "127.0.0.1", &mut rename).unwrap();
    let before = fs::read(&fx.path).unwrap();

    let mut fail_rename = |_from: &Path, _to: &Path| -> std::io::Result<()> {
        Err(std::io::Error::other("simulated rename failure"))
    };
    assert!(save_at(&fx.path, "t", "127.0.0.2", &mut fail_rename).is_err());
    assert_eq!(fs::read(&fx.path).unwrap(), before);
    assert!(fx.leftovers().is_empty());
    assert_eq!(list_at(&fx.path).unwrap(), vec![entry]);
}

#[test]
fn invalid_names_and_addresses_are_rejected_before_writing() {
    let fx = StoreFixture::new("invalid-input");
    let mut rename = default_rename;
    for (name, address) in [
        ("", "127.0.0.1"),
        ("   ", "127.0.0.1"),
        ("bad\nname", "127.0.0.1"),
        ("ok", ""),
        ("ok", "http://example.com"),
        ("ok", "example.com:99999"),
    ] {
        assert!(save_at(&fx.path, name, address, &mut rename).is_err());
    }
    assert!(!fx.path.exists());
}

#[test]
fn reparse_servers_file_is_rejected_without_touching_outside_target() {
    let fx = StoreFixture::new("reparse");
    let outside = fx.base.join("outside");
    fs::create_dir_all(&outside).unwrap();
    #[cfg(windows)]
    {
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&fx.path)
            .arg(&outside)
            .status()
            .expect("创建目录联接");
        assert!(status.success());
        let mut rename = default_rename;
        assert!(list_at(&fx.path).is_err());
        assert!(save_at(&fx.path, "s", "127.0.0.1", &mut rename).is_err());
        assert!(fs::read_dir(&outside).unwrap().next().is_none());
        let _ = fs::remove_dir(&fx.path);
    }
    #[cfg(not(windows))]
    {
        let target = fx.base.join("target.json");
        fs::write(&target, b"untouched").unwrap();
        std::os::unix::fs::symlink(&target, &fx.path).unwrap();
        let mut rename = default_rename;
        assert!(list_at(&fx.path).is_err());
        assert!(save_at(&fx.path, "s", "127.0.0.1", &mut rename).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"untouched");
    }
}

// ---------------------------------------------------------------------------
// 合成 loopback 状态服务器
// ---------------------------------------------------------------------------

fn test_varint(mut value: i32) -> Vec<u8> {
    let mut out = Vec::new();
    let mut v = value as u32;
    loop {
        let mut byte = (v & 0x7F) as u8;
        v >>= 7;
        if v != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if v == 0 {
            break;
        }
    }
    out
}

fn status_packet_with_id(packet_id: i32, json: &str) -> Vec<u8> {
    let mut payload = test_varint(packet_id);
    payload.extend_from_slice(&test_varint(json.len() as i32));
    payload.extend_from_slice(json.as_bytes());
    let mut packet = test_varint(payload.len() as i32);
    packet.extend_from_slice(&payload);
    packet
}

fn status_packet(json: &str) -> Vec<u8> {
    status_packet_with_id(0, json)
}

fn read_test_packet(stream: &mut TcpStream) -> Vec<u8> {
    let mut len = 0usize;
    let mut shift = 0u32;
    loop {
        let mut byte = [0u8; 1];
        stream.read_exact(&mut byte).expect("读取测试包长度");
        len |= usize::from(byte[0] & 0x7F) << shift;
        if byte[0] & 0x80 == 0 {
            break;
        }
        shift += 7;
    }
    let mut body = vec![0u8; len];
    if len > 0 {
        stream.read_exact(&mut body).expect("读取测试包体");
    }
    body
}

fn loopback_address(port: u16) -> ServerAddress {
    parse_address(&format!("127.0.0.1:{port}")).unwrap()
}

#[test]
fn status_parses_valid_synthetic_server_response() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let handshake = read_test_packet(&mut stream);
        assert!(!handshake.is_empty());
        assert_eq!(handshake[0], 0, "握手包 ID 应为 0");
        let request = read_test_packet(&mut stream);
        assert_eq!(request, vec![0], "状态请求包 ID 应为 0");
        let json = r#"{"description":{"text":"§aHello","extra":[{"text":"  World\n"}]},"players":{"online":3,"max":20},"version":{"name":"1.20.4"}}"#;
        stream.write_all(&status_packet(json)).unwrap();
        stream.flush().unwrap();
    });
    let text = status_with_timeout(&loopback_address(port), Duration::from_secs(2)).unwrap();
    handle.join().unwrap();
    assert!(text.contains("玩家 3/20"), "{text}");
    assert!(text.contains("版本 1.20.4"), "{text}");
    assert!(text.contains("Hello World"), "{text}");
    assert!(!text.contains('§'), "{text}");
    assert!(text.chars().count() <= 200);
}

#[test]
fn status_times_out_against_silent_synthetic_server() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = thread::spawn(move || {
        let (_stream, _) = listener.accept().unwrap();
        thread::sleep(Duration::from_millis(350));
    });
    let started = Instant::now();
    let result = status_with_timeout(&loopback_address(port), Duration::from_millis(120));
    let elapsed = started.elapsed();
    handle.join().unwrap();
    let err = result.unwrap_err();
    assert!(err.contains("超时"), "{err}");
    assert!(elapsed < Duration::from_millis(320), "耗时 {elapsed:?}");
}

#[test]
fn status_rejects_malformed_packets_and_json() {
    let cases: Vec<(&str, Vec<u8>)> = vec![
        (
            "过长的 VarInt",
            vec![0xFF, 0xFF, 0xFF, 0xFF, 0xFF],
        ),
        (
            "超长数据包",
            test_varint((MAX_STATUS_PACKET_BYTES + 1) as i32),
        ),
        (
            "错误包 ID",
            status_packet_with_id(1, r#"{"description":"x"}"#),
        ),
        ("损坏 JSON", status_packet("{broken")),
        ("JSON 非对象", status_packet("[1,2,3]")),
        (
            "长度不一致",
            {
                let mut payload = vec![0u8];
                payload.extend_from_slice(&test_varint(5));
                payload.extend_from_slice(b"{}");
                let mut packet = test_varint(payload.len() as i32);
                packet.extend_from_slice(&payload);
                packet
            },
        ),
        (
            "MOTD 类型错误",
            status_packet(r#"{"description":{"text":123}}"#),
        ),
        (
            "players 字段错误",
            status_packet(r#"{"description":"x","players":{"online":-1,"max":20}}"#),
        ),
    ];
    for (name, response) in cases {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let _ = read_test_packet(&mut stream);
            let _ = read_test_packet(&mut stream);
            let _ = stream.write_all(&response);
            let _ = stream.flush();
        });
        let result = status_with_timeout(&loopback_address(port), Duration::from_millis(800));
        let _ = handle.join();
        assert!(result.is_err(), "{name} 应被拒绝");
    }
}

#[test]
fn status_fails_on_closed_loopback_port_or_missing_timeout() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let addr = loopback_address(port);
    assert!(status_with_timeout(&addr, Duration::from_millis(500)).is_err());
    assert!(status_with_timeout(&addr, Duration::ZERO).is_err());
}

// ---------------------------------------------------------------------------
// 版本直连能力核实
// ---------------------------------------------------------------------------

struct GameFixture {
    base: PathBuf,
    root: PathBuf,
}

impl GameFixture {
    fn new(tag: &str) -> Self {
        let base = crate::util::temp_test_dir(&format!("servers-support-{tag}"));
        let root = base.join("game");
        fs::create_dir_all(root.join("versions")).unwrap();
        Self { base, root }
    }

    fn write_version(&self, dir_name: &str, json: &serde_json::Value) {
        let dir = self.root.join("versions").join(dir_name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join(format!("{dir_name}.json")),
            serde_json::to_vec_pretty(json).unwrap(),
        )
        .unwrap();
    }
}

impl Drop for GameFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

fn quickplay_json(id: &str, kind: &str) -> serde_json::Value {
    json!({
        "id": id,
        "type": kind,
        "mainClass": "net.minecraft.client.main.Main",
        "assets": "5",
        "arguments": {
            "game": [
                "--username", "${auth_player_name}",
                "--version", "${version_name}",
                {
                    "rules": [{"action": "allow", "features": {"is_quick_play_multiplayer": true}}],
                    "value": ["--quickPlayMultiplayer", "${quickPlayMultiplayer}"]
                }
            ],
            "jvm": []
        }
    })
}

fn modern_legacy_json(id: &str, kind: &str) -> serde_json::Value {
    json!({
        "id": id,
        "type": kind,
        "mainClass": "net.minecraft.client.main.Main",
        "assets": "1.19",
        "arguments": {
            "game": [
                "--username", "${auth_player_name}",
                "--version", "${version_name}"
            ],
            "jvm": []
        }
    })
}

#[test]
fn support_accepts_only_known_release_with_matching_metadata_evidence() {
    let fx = GameFixture::new("accept");
    fx.write_version("1.20.4", &quickplay_json("1.20.4", "release"));
    let proof = resolve_support(&fx.root, "1.20.4").unwrap();
    assert_eq!(proof.mode(), DirectMode::QuickPlay);
    validate_support(&fx.root, "1.20.4").unwrap();

    fx.write_version("26.3", &quickplay_json("26.3", "release"));
    assert_eq!(
        resolve_support(&fx.root, "26.3").unwrap().mode(),
        DirectMode::QuickPlay
    );

    fx.write_version("1.19.4", &modern_legacy_json("1.19.4", "release"));
    assert_eq!(
        resolve_support(&fx.root, "1.19.4").unwrap().mode(),
        DirectMode::Legacy
    );

    fx.write_version(
        "1.12.2",
        &json!({
            "id": "1.12.2",
            "type": "release",
            "mainClass": "net.minecraft.client.main.Main",
            "minecraftArguments": "--username ${auth_player_name} --version ${version_name} --gameDir ${game_directory}"
        }),
    );
    assert_eq!(
        resolve_support(&fx.root, "1.12.2").unwrap().mode(),
        DirectMode::Legacy
    );
}

#[test]
fn support_rejects_snapshots_unknown_versions_and_missing_evidence() {
    let fx = GameFixture::new("reject");
    fx.write_version("1.20.4", &quickplay_json("1.20.4", "release"));

    // 快照 / 非正式版
    fx.write_version("1.20-pre1", &quickplay_json("1.20-pre1", "snapshot"));
    assert!(validate_support(&fx.root, "1.20-pre1").is_err());
    fx.write_version("24w14potato", &quickplay_json("24w14potato", "snapshot"));
    assert!(validate_support(&fx.root, "24w14potato").is_err());
    fx.write_version("1.20.4-snap", &quickplay_json("1.20.4", "snapshot"));
    assert!(validate_support(&fx.root, "1.20.4-snap").is_err());

    // 未知 / 过旧版本
    fx.write_version("1.19.99", &modern_legacy_json("1.19.99", "release"));
    assert!(validate_support(&fx.root, "1.19.99").is_err());
    fx.write_version("1.5.2", &modern_legacy_json("1.5.2", "release"));
    assert!(validate_support(&fx.root, "1.5.2").is_err());
    fx.write_version("26.4", &quickplay_json("26.4", "release"));
    assert!(validate_support(&fx.root, "26.4").is_err());

    // 1.20+ 缺少 quickPlay 元数据证据
    fx.write_version("1.20.1", &modern_legacy_json("1.20.1", "release"));
    assert!(validate_support(&fx.root, "1.20.1").is_err());

    // 旧版混入 quickPlay 证据
    fx.write_version(
        "1.19.3",
        &quickplay_json("1.19.3", "release"),
    );
    assert!(validate_support(&fx.root, "1.19.3").is_err());

    // 旧版缺少 launch 参数证据
    fx.write_version(
        "1.18.2",
        &json!({
            "id": "1.18.2",
            "type": "release",
            "mainClass": "net.minecraft.client.main.Main",
            "arguments": {"game": ["--gameDir", "${game_directory}"], "jvm": []}
        }),
    );
    assert!(validate_support(&fx.root, "1.18.2").is_err());

    // 不存在的版本
    assert!(validate_support(&fx.root, "1.20.4-missing").is_err());
    assert!(validate_support(&fx.root, "../1.20.4").is_err());
}

#[test]
fn support_rejects_duplicate_or_incomplete_quickplay_metadata() {
    let fx = GameFixture::new("duplicate");
    fx.write_version(
        "1.20.2",
        &json!({
            "id": "1.20.2",
            "type": "release",
            "mainClass": "net.minecraft.client.main.Main",
            "arguments": {
                "game": [
                    "--username", "${auth_player_name}",
                    "--version", "${version_name}",
                    {"rules": [{"action": "allow", "features": {"is_quick_play_multiplayer": true}}],
                     "value": ["--quickPlayMultiplayer", "${quickPlayMultiplayer}"]},
                    {"rules": [{"action": "allow", "features": {"is_quick_play_multiplayer": true}}],
                     "value": ["--quickPlayMultiplayer", "${quickPlayMultiplayer}"]}
                ],
                "jvm": []
            }
        }),
    );
    assert!(validate_support(&fx.root, "1.20.2").is_err());

    fx.write_version(
        "1.20.3",
        &json!({
            "id": "1.20.3",
            "type": "release",
            "mainClass": "net.minecraft.client.main.Main",
            "arguments": {
                "game": [
                    "--username", "${auth_player_name}",
                    "--version", "${version_name}",
                    {"rules": [{"action": "allow", "features": {"is_quick_play_multiplayer": true}}],
                     "value": ["--quickPlayMultiplayer"]}
                ],
                "jvm": []
            }
        }),
    );
    assert!(validate_support(&fx.root, "1.20.3").is_err());
}

#[test]
fn support_resolves_loader_instance_through_inherits_chain() {
    let fx = GameFixture::new("chain");
    fx.write_version("1.20.4", &quickplay_json("1.20.4", "release"));
    fx.write_version(
        "MyPack",
        &json!({
            "id": "MyPack",
            "type": "release",
            "inheritsFrom": "1.20.4",
            "clientVersion": "1.20.4",
            "mainClass": "net.fabricmc.loader.impl.launch.knot.KnotClient"
        }),
    );
    let proof = resolve_support(&fx.root, "MyPack").unwrap();
    assert_eq!(proof.mode(), DirectMode::QuickPlay);
    assert!(validate_support(&fx.root, "MyPack").is_ok());

    // 继承链基础版本矛盾
    fx.write_version(
        "Conflict",
        &json!({
            "id": "Conflict",
            "type": "release",
            "inheritsFrom": "1.20.4",
            "clientVersion": "1.19.4",
            "mainClass": "net.fabricmc.loader.impl.launch.knot.KnotClient"
        }),
    );
    assert!(validate_support(&fx.root, "Conflict").is_err());
}

#[test]
fn support_proof_detects_metadata_replacement() {
    let fx = GameFixture::new("changed");
    fx.write_version("1.20.4", &quickplay_json("1.20.4", "release"));
    let proof = resolve_support(&fx.root, "1.20.4").unwrap();
    assert_eq!(
        verify_support_unchanged(&fx.root, "1.20.4", &proof).unwrap(),
        DirectMode::QuickPlay
    );

    fx.write_version("1.20.4", &modern_legacy_json("1.20.4", "release"));
    assert!(verify_support_unchanged(&fx.root, "1.20.4", &proof).is_err());
}

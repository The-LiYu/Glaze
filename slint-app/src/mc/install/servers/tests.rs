use super::*;
use serde_json::json;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex};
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
fn support_accepts_single_merged_loader_metadata_with_known_client_version() {
    let fx = GameFixture::new("merged-loader");

    // Glaze 合并后的 Fabric/Quilt 单层 JSON：id 为实例名，clientVersion 声明底座。
    let mut fabric = quickplay_json("1.20.1-Fabric_0.20.1", "release");
    fabric["clientVersion"] = json!("1.20.1");
    fx.write_version("1.20.1-Fabric_0.20.1", &fabric);
    let proof = resolve_support(&fx.root, "1.20.1-Fabric_0.20.1").unwrap();
    assert_eq!(proof.mode(), DirectMode::QuickPlay);
    assert_eq!(
        proof.merged().main_class,
        "net.minecraft.client.main.Main"
    );

    // 克隆/整合包改名实例：id 不含版本号，采信已知 clientVersion。
    let mut renamed = modern_legacy_json("副本", "release");
    renamed["clientVersion"] = json!("1.19.4");
    fx.write_version("副本", &renamed);
    assert_eq!(
        resolve_support(&fx.root, "副本").unwrap().mode(),
        DirectMode::Legacy
    );

    // 单层合并 JSON 的 id 本身是另一个已知稳定正式版：仍判矛盾。
    let mut conflict = quickplay_json("1.19.4", "release");
    conflict["clientVersion"] = json!("1.20.1");
    fx.write_version("1.19.4", &conflict);
    let err = validate_support(&fx.root, "1.19.4").unwrap_err();
    assert!(err.contains("矛盾"), "{err}");

    // 缺少 clientVersion 且 id 被改名的单层 JSON 无法确定底座，拒绝。
    fx.write_version(
        "RenamedNoCV",
        &modern_legacy_json("RenamedNoCV", "release"),
    );
    assert!(validate_support(&fx.root, "RenamedNoCV").is_err());
}

#[test]
fn support_legacy_evidence_matches_actual_argument_branch() {
    let fx = GameFixture::new("legacy-branch");

    // arguments 为 Some 时实际启动只走 modern 分支；
    // 即使 minecraftArguments 完整也必须按 modern 严格校验并拒绝。
    fx.write_version(
        "1.19.4",
        &json!({
            "id": "1.19.4",
            "type": "release",
            "mainClass": "net.minecraft.client.main.Main",
            "arguments": {"game": ["--gameDir", "${game_directory}"], "jvm": []},
            "minecraftArguments": "--username ${auth_player_name} --version ${version_name}"
        }),
    );
    let err = validate_support(&fx.root, "1.19.4").unwrap_err();
    assert!(err.contains("传统启动参数证据"), "{err}");

    // arguments 为 Some 且 modern 完整：忽略残缺/含 quickPlay 标记的 minecraftArguments。
    fx.write_version(
        "1.19.3",
        &json!({
            "id": "1.19.3",
            "type": "release",
            "mainClass": "net.minecraft.client.main.Main",
            "arguments": {
                "game": ["--username", "${auth_player_name}", "--version", "${version_name}"],
                "jvm": []
            },
            "minecraftArguments": "--quickPlayMultiplayer ${quickPlayMultiplayer}"
        }),
    );
    assert_eq!(
        resolve_support(&fx.root, "1.19.3").unwrap().mode(),
        DirectMode::Legacy
    );

    // arguments 为 None：按与实际启动 split_args 相同的规则去引号后核验。
    fx.write_version(
        "1.12.2",
        &json!({
            "id": "1.12.2",
            "type": "release",
            "mainClass": "net.minecraft.client.main.Main",
            "minecraftArguments": "\"--username\" \"${auth_player_name}\" \"--version\" \"${version_name}\""
        }),
    );
    assert_eq!(
        resolve_support(&fx.root, "1.12.2").unwrap().mode(),
        DirectMode::Legacy
    );

    // 去引号后才暴露的 quickPlay 标记：旧版原始参数拒绝。
    fx.write_version(
        "1.18.2",
        &json!({
            "id": "1.18.2",
            "type": "release",
            "mainClass": "net.minecraft.client.main.Main",
            "minecraftArguments": "--username x --version y \"--quickPlayMultiplayer\" z"
        }),
    );
    assert!(validate_support(&fx.root, "1.18.2").is_err());

    // 残缺的旧版原始参数拒绝。
    fx.write_version(
        "1.17.1",
        &json!({
            "id": "1.17.1",
            "type": "release",
            "mainClass": "net.minecraft.client.main.Main",
            "minecraftArguments": "--username ${auth_player_name}"
        }),
    );
    assert!(validate_support(&fx.root, "1.17.1").is_err());
}

#[test]
fn support_proof_is_send_and_carries_merged_version_json() {
    fn assert_send<T: Send>() {}
    assert_send::<SupportProof>();

    let fx = GameFixture::new("proof-merged");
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
    // 证明携带的是合并后的元数据：保留子层 mainClass 与父层 quickPlay 参数。
    assert_eq!(
        proof.merged().main_class,
        "net.fabricmc.loader.impl.launch.knot.KnotClient"
    );
    assert_eq!(proof.merged().id, "MyPack");
    assert!(proof.merged().arguments.is_some());
    verify_support_unchanged(&fx.root, "MyPack", &proof).unwrap();

    // 元数据被替换后，同一证明不再通过。
    fx.write_version("1.20.4", &modern_legacy_json("1.20.4", "release"));
    assert!(verify_support_unchanged(&fx.root, "MyPack", &proof).is_err());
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

// ---------------------------------------------------------------------------
// 存储读-改-写身份与摘要保护
// ---------------------------------------------------------------------------

#[test]
fn read_modify_write_rejects_in_place_modification_and_preserves_foreign_content() {
    let fx = StoreFixture::new("rw-modify");
    let mut rename = default_rename;
    save_at(&fx.path, "原条目", "127.0.0.1:25565", &mut rename).unwrap();
    let foreign = format!(
        r#"{{"schema":1,"servers":[{{"id":"{}","name":"外来条目","address":"127.0.0.2:25565"}}]}}"#,
        uuid::Uuid::new_v4()
    );
    let mut hook = |path: &Path| {
        fs::write(path, foreign.as_bytes()).unwrap();
    };
    let err = save_at_inner(
        &fx.path,
        "新条目",
        "127.0.0.3:25565",
        &mut rename,
        &mut hook,
    )
    .unwrap_err();
    assert!(
        err.contains("替换") || err.contains("修改"),
        "应以身份/摘要变化拒绝：{err}"
    );
    assert_eq!(fs::read(&fx.path).unwrap(), foreign.as_bytes());
    assert!(fx.leftovers().is_empty(), "不应残留临时文件");
    assert_eq!(list_at(&fx.path).unwrap()[0].name, "外来条目");
}

#[test]
fn read_modify_write_rejects_replaced_target_identity() {
    let fx = StoreFixture::new("rw-replace");
    let mut rename = default_rename;
    save_at(&fx.path, "原条目", "127.0.0.1:25565", &mut rename).unwrap();
    let foreign = format!(
        r#"{{"schema":1,"servers":[{{"id":"{}","name":"替换条目","address":"127.0.0.4:25565"}}]}}"#,
        uuid::Uuid::new_v4()
    );
    let staged = fx.path.parent().unwrap().join("foreign-stage.json");
    let mut hook = |path: &Path| {
        fs::write(&staged, foreign.as_bytes()).unwrap();
        fs::rename(&staged, path).unwrap();
    };
    let err = save_at_inner(
        &fx.path,
        "新条目",
        "127.0.0.5:25565",
        &mut rename,
        &mut hook,
    )
    .unwrap_err();
    assert!(
        err.contains("替换") || err.contains("修改"),
        "应以外来替换拒绝：{err}"
    );
    assert_eq!(fs::read(&fx.path).unwrap(), foreign.as_bytes());
    assert!(!staged.exists());
    assert!(fx.leftovers().is_empty());
}

#[test]
fn absent_target_never_overwrites_foreign_file_appearing_mid_operation() {
    let fx = StoreFixture::new("rw-absent");
    let mut rename = default_rename;
    let foreign = format!(
        r#"{{"schema":1,"servers":[{{"id":"{}","name":"抢占条目","address":"127.0.0.6:25565"}}]}}"#,
        uuid::Uuid::new_v4()
    );
    let mut hook = |path: &Path| {
        fs::write(path, foreign.as_bytes()).unwrap();
    };
    let err = save_at_inner(&fx.path, "新条目", "127.0.0.7:25565", &mut rename, &mut hook)
        .unwrap_err();
    assert!(
        err.contains("替换") || err.contains("修改"),
        "原不存在时出现外来文件应拒绝：{err}"
    );
    assert_eq!(fs::read(&fx.path).unwrap(), foreign.as_bytes());
    assert!(fx.leftovers().is_empty());
}

#[test]
fn no_replace_publish_keeps_existing_foreign_target() {
    let fx = StoreFixture::new("no-replace");
    let pin = PlainParentPin::open(&fx.path).unwrap();
    let tmp = pin.path.join("servers.json.owned.tmp");
    let (mut file, temp_id) = create_owned_temp(&tmp).unwrap();
    file.write_all(b"{\"schema\":1,\"servers\":[]}").unwrap();
    file.sync_all().unwrap();
    let target = pin.path.join("servers.json");
    fs::write(&target, b"foreign-target").unwrap();
    let result = publish_owned_temp_no_replace(&file, &tmp, &target);
    assert!(result.is_err(), "目标存在时无覆盖发布必须失败");
    assert_eq!(fs::read(&target).unwrap(), b"foreign-target");
    drop(file);
    cleanup_owned_temp(&tmp, temp_id);
    assert!(!tmp.exists(), "自有临时文件应清理");
}

#[test]
fn cleanup_removes_only_owned_temp_and_preserves_replaced_foreign_temp() {
    let fx = StoreFixture::new("temp-swap");
    let pin = PlainParentPin::open(&fx.path).unwrap();
    let tmp = pin.path.join("servers.json.owned.tmp");
    let (file, temp_id) = create_owned_temp(&tmp).unwrap();
    drop(file);
    fs::remove_file(&tmp).unwrap();
    fs::write(&tmp, b"foreign-temp").unwrap();
    cleanup_owned_temp(&tmp, temp_id);
    assert_eq!(fs::read(&tmp).unwrap(), b"foreign-temp");
    fs::remove_file(&tmp).unwrap();
    let (file, temp_id) = create_owned_temp(&tmp).unwrap();
    drop(file);
    cleanup_owned_temp(&tmp, temp_id);
    assert!(!tmp.exists(), "自有临时文件仍应可清理");
}

#[test]
fn parent_pin_is_held_and_verified_before_publish() {
    let fx = StoreFixture::new("parent-pin");
    let pin = PlainParentPin::open(&fx.path).unwrap();
    pin.verify().unwrap();
    #[cfg(windows)]
    {
        let moved = pin.path.parent().unwrap().join("state-moved");
        assert!(
            fs::rename(&pin.path, &moved).is_err(),
            "持有 parent/祖先 pin 时不应允许目录被改名替换"
        );
        pin.verify().unwrap();
    }
}

// ---------------------------------------------------------------------------
// 有界 DNS 解析槽与统一 deadline
// ---------------------------------------------------------------------------

struct DnsGate {
    state: Mutex<(usize, usize, bool)>,
    cv: Condvar,
    calls: AtomicUsize,
}

impl DnsGate {
    fn new() -> Self {
        Self {
            state: Mutex::new((0, 0, false)),
            cv: Condvar::new(),
            calls: AtomicUsize::new(0),
        }
    }

    fn enter(&self) {
        let mut state = self.state.lock().unwrap();
        state.0 += 1;
        self.cv.notify_all();
        while !state.2 {
            state = self.cv.wait(state).unwrap();
        }
    }

    fn leave(&self) {
        let mut state = self.state.lock().unwrap();
        state.1 += 1;
        self.cv.notify_all();
    }

    fn release(&self) {
        let mut state = self.state.lock().unwrap();
        state.2 = true;
        self.cv.notify_all();
    }

    fn wait_for(&self, timeout: Duration, cond: impl Fn(&(usize, usize, bool)) -> bool) {
        let deadline = Instant::now() + timeout;
        let mut state = self.state.lock().unwrap();
        loop {
            if cond(&state) {
                return;
            }
            let now = Instant::now();
            assert!(now < deadline, "等待 DNS 解析线程状态超时");
            let (next, _) = self.cv.wait_timeout(state, deadline - now).unwrap();
            state = next;
        }
    }

    fn wait_entered(&self, count: usize, timeout: Duration) {
        self.wait_for(timeout, |s| s.0 >= count);
    }

    fn wait_exited(&self, count: usize, timeout: Duration) {
        self.wait_for(timeout, |s| s.1 >= count);
    }
}

fn gated_resolver(gate: &Arc<DnsGate>) -> EndpointResolver {
    let gate = Arc::clone(gate);
    EndpointResolver::new(move |_name: &str, port: u16| {
        gate.calls.fetch_add(1, Ordering::SeqCst);
        gate.enter();
        gate.leave();
        Ok(vec![SocketAddr::new(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            port,
        )])
    })
}

fn wait_resolver_slots_free(resolver: &EndpointResolver) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while resolver.in_flight.load(Ordering::Acquire) != 0 {
        assert!(Instant::now() < deadline, "解析槽未释放");
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn status_deadline_includes_injected_slow_dns_resolver() {
    let gate = Arc::new(DnsGate::new());
    let resolver = gated_resolver(&gate);
    let addr = parse_address("slow.example.com:25565").unwrap();
    let started = Instant::now();
    let result = status_with_timeout_with_resolver(&addr, Duration::from_millis(120), &resolver);
    let elapsed = started.elapsed();
    let err = result.unwrap_err();
    assert!(err.contains("超时"), "{err}");
    assert!(
        elapsed < Duration::from_secs(1),
        "DNS 必须计入统一超时：{elapsed:?}"
    );
    gate.wait_entered(1, Duration::from_secs(1));
    assert_eq!(gate.calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        resolver.in_flight.load(Ordering::Acquire),
        1,
        "调用方返回后阻塞解析仍只占用一个有界槽"
    );
    gate.release();
    gate.wait_exited(1, Duration::from_secs(2));
    wait_resolver_slots_free(&resolver);
}

#[test]
fn resolver_capacity_bounds_blocked_threads_and_rejects_excess() {
    let gate = Arc::new(DnsGate::new());
    let resolver = Arc::new(gated_resolver(&gate));
    let addr = Arc::new(parse_address("busy.example.com:25565").unwrap());
    let mut handles = Vec::new();
    for _ in 0..MAX_RESOLVER_SLOTS {
        let resolver = Arc::clone(&resolver);
        let addr = Arc::clone(&addr);
        handles.push(thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            resolve_endpoints_with(&addr, deadline, &resolver)
        }));
    }
    gate.wait_entered(MAX_RESOLVER_SLOTS, Duration::from_secs(2));
    assert_eq!(
        resolver.in_flight.load(Ordering::Acquire),
        MAX_RESOLVER_SLOTS
    );
    let started = Instant::now();
    let fifth = resolve_endpoints_with(
        &addr,
        Instant::now() + Duration::from_secs(5),
        &resolver,
    );
    let elapsed = started.elapsed();
    let err = fifth.unwrap_err();
    assert!(err.contains("繁忙"), "{err}");
    assert!(
        elapsed < Duration::from_millis(500),
        "容量已满应立即拒绝：{elapsed:?}"
    );
    assert_eq!(
        gate.calls.load(Ordering::SeqCst),
        MAX_RESOLVER_SLOTS,
        "不应启动第 5 个解析线程"
    );
    gate.release();
    gate.wait_exited(MAX_RESOLVER_SLOTS, Duration::from_secs(2));
    for handle in handles {
        let endpoints = handle.join().unwrap().unwrap();
        assert_eq!(endpoints.len(), 1);
    }
    wait_resolver_slots_free(&resolver);
}

#[test]
fn expired_deadline_rejects_without_resolver_and_ip_bypasses_dns() {
    let gate = Arc::new(DnsGate::new());
    let resolver = gated_resolver(&gate);
    let dns = parse_address("late.example.com:25565").unwrap();
    let err = resolve_endpoints_with(&dns, Instant::now(), &resolver).unwrap_err();
    assert!(err.contains("超时"), "{err}");
    assert_eq!(gate.calls.load(Ordering::SeqCst), 0);
    assert_eq!(resolver.in_flight.load(Ordering::Acquire), 0);

    let v4 = parse_address("127.0.0.1:25570").unwrap();
    let v4_eps =
        resolve_endpoints_with(&v4, Instant::now() + Duration::from_secs(1), &resolver).unwrap();
    assert_eq!(
        v4_eps,
        vec![SocketAddr::new(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            25570
        )]
    );
    let v6 = parse_address("[::1]:25571").unwrap();
    let v6_eps =
        resolve_endpoints_with(&v6, Instant::now() + Duration::from_secs(1), &resolver).unwrap();
    assert_eq!(
        v6_eps,
        vec![SocketAddr::new(
            IpAddr::V6(Ipv6Addr::LOCALHOST),
            25571
        )]
    );
    assert_eq!(gate.calls.load(Ordering::SeqCst), 0, "IP 地址不应走 DNS");
}

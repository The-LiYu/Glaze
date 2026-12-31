use super::*;
use serde_json::json;
use std::fs;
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
// 只读实例 servers.dat（Java NBT / GZIP）
// ---------------------------------------------------------------------------

struct DatFixture {
    base: PathBuf,
    dir: PathBuf,
}

impl DatFixture {
    fn new(tag: &str) -> Self {
        let base = crate::util::temp_test_dir(&format!("servers-dat-{tag}"));
        let dir = base.join("instance");
        fs::create_dir_all(&dir).unwrap();
        Self { base, dir }
    }

    fn write_dat(&self, bytes: &[u8]) {
        fs::write(self.dir.join("servers.dat"), bytes).unwrap();
    }
}

impl Drop for DatFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

#[derive(Clone, Copy)]
struct TestServer<'a> {
    name: Option<&'a str>,
    ip: Option<&'a str>,
    hidden: bool,
    icon: Option<&'a str>,
}

impl<'a> TestServer<'a> {
    fn new(name: &'a str, ip: &'a str) -> Self {
        Self {
            name: Some(name),
            ip: Some(ip),
            hidden: false,
            icon: None,
        }
    }
}

fn push_nbt_str(out: &mut Vec<u8>, s: &str) {
    let bytes = s.as_bytes();
    out.extend_from_slice(&u16::try_from(bytes.len()).expect("NBT 字符串过长").to_be_bytes());
    out.extend_from_slice(bytes);
}

fn push_named_str(out: &mut Vec<u8>, name: &str, value: &str) {
    out.push(TAG_STRING);
    push_nbt_str(out, name);
    push_nbt_str(out, value);
}

fn push_named_byte(out: &mut Vec<u8>, name: &str, value: i8) {
    out.push(TAG_BYTE);
    push_nbt_str(out, name);
    out.push(value as u8);
}

fn build_servers_nbt(servers: &[TestServer<'_>]) -> Vec<u8> {
    let mut out = Vec::new();
    out.push(TAG_COMPOUND);
    push_nbt_str(&mut out, "");
    out.push(TAG_LIST);
    push_nbt_str(&mut out, "servers");
    out.push(TAG_COMPOUND);
    out.extend_from_slice(
        &i32::try_from(servers.len())
            .expect("条目过多")
            .to_be_bytes(),
    );
    for server in servers {
        if server.hidden {
            push_named_byte(&mut out, "hidden", 1);
        }
        if let Some(name) = server.name {
            push_named_str(&mut out, "name", name);
        }
        if let Some(ip) = server.ip {
            push_named_str(&mut out, "ip", ip);
        }
        if let Some(icon) = server.icon {
            push_named_str(&mut out, "icon", icon);
        }
        out.push(TAG_END);
    }
    out.push(TAG_END);
    out
}

fn gzip(data: &[u8]) -> Vec<u8> {
    use flate2::write::GzEncoder;
    use flate2::Compression;
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    enc.write_all(data).unwrap();
    enc.finish().unwrap()
}

fn tiny_png() -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, 2, 2);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().unwrap();
        writer
            .write_image_data(&[
                255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 0, 255,
            ])
            .unwrap();
    }
    out
}

#[test]
fn read_servers_dat_missing_file_returns_empty() {
    let fx = DatFixture::new("missing");
    assert_eq!(read_servers_dat(&fx.dir).unwrap(), Vec::new());
    assert_eq!(
        read_servers_dat(&fx.base.join("no-such-dir")).unwrap(),
        Vec::new()
    );
}

#[test]
fn servers_dat_parses_chinese_icons_and_skips_hidden_or_invalid_entries() {
    let fx = DatFixture::new("parse");
    let png = tiny_png();
    use base64::Engine;
    let icon_b64 = base64::engine::general_purpose::STANDARD.encode(&png);
    let data_uri = format!("data:image/png;base64,{icon_b64}");
    let nbt = build_servers_nbt(&[
        TestServer {
            name: Some("阿尔法😀"),
            ip: Some("Play.Example.COM:25570"),
            hidden: false,
            icon: Some(icon_b64.as_str()),
        },
        TestServer {
            name: Some("隐藏服"),
            ip: Some("hidden.example.test:25565"),
            hidden: true,
            icon: None,
        },
        TestServer {
            name: Some("无效地址"),
            ip: Some("http://bad.invalid"),
            hidden: false,
            icon: None,
        },
        TestServer {
            name: Some(""),
            ip: Some("empty.example.test"),
            hidden: false,
            icon: None,
        },
        TestServer {
            name: None,
            ip: Some("noname.example.test"),
            hidden: false,
            icon: None,
        },
        TestServer {
            name: Some("缺少地址"),
            ip: None,
            hidden: false,
            icon: None,
        },
        TestServer {
            name: Some("DataURI图标"),
            ip: Some("uri.example.test"),
            hidden: false,
            icon: Some(data_uri.as_str()),
        },
        TestServer {
            name: Some("损坏图标"),
            ip: Some("badicon.example.test"),
            hidden: false,
            icon: Some("not-base64!!"),
        },
        TestServer {
            name: Some("控制字符\n坏"),
            ip: Some("ctrl.example.test"),
            hidden: false,
            icon: None,
        },
    ]);
    fx.write_dat(&gzip(&nbt));
    let list = read_servers_dat(&fx.dir).unwrap();
    assert_eq!(list.len(), 3);
    assert_eq!(list[0].name, "阿尔法😀");
    assert_eq!(list[0].address, "play.example.com:25570");
    assert_eq!(list[0].icon.as_deref(), Some(png.as_slice()));
    assert_eq!(list[1].name, "DataURI图标");
    assert_eq!(list[1].address, "uri.example.test:25565");
    assert_eq!(list[1].icon.as_deref(), Some(png.as_slice()));
    assert_eq!(list[2].name, "损坏图标");
    assert_eq!(list[2].address, "badicon.example.test:25565");
    assert_eq!(list[2].icon, None);
}

#[test]
fn servers_dat_accepts_raw_nbt_and_gzip() {
    let fx = DatFixture::new("formats");
    let nbt = build_servers_nbt(&[TestServer::new("固定", "fixed.example.test")]);
    fx.write_dat(&nbt);
    let raw = read_servers_dat(&fx.dir).unwrap();
    assert_eq!(raw.len(), 1);
    assert_eq!(raw[0].name, "固定");
    fx.write_dat(&gzip(&nbt));
    let fixed = read_servers_dat(&fx.dir).unwrap();
    assert_eq!(fixed, raw);
}

#[test]
fn servers_dat_reports_corrupt_or_oversized_files() {
    let fx = DatFixture::new("corrupt");
    let nbt = build_servers_nbt(&[TestServer::new("A", "a.example.test")]);
    let gz = gzip(&nbt);

    fx.write_dat(b"");
    assert!(read_servers_dat(&fx.dir)
        .unwrap_err()
        .contains("不是有效的"));

    fx.write_dat(b"not a servers file");
    assert!(read_servers_dat(&fx.dir).is_err());

    fx.write_dat(&gz[..gz.len() - 3]);
    assert!(read_servers_dat(&fx.dir).is_err());

    let mut bad_crc = gz.clone();
    let last = bad_crc.len() - 1;
    bad_crc[last] ^= 0xFF;
    fx.write_dat(&bad_crc);
    assert!(read_servers_dat(&fx.dir).is_err());

    let mut trailing = gz.clone();
    trailing.push(0);
    fx.write_dat(&trailing);
    assert!(read_servers_dat(&fx.dir)
        .unwrap_err()
        .contains("多余"));

    let mut trailing_nbt = nbt.clone();
    trailing_nbt.push(0);
    fx.write_dat(&trailing_nbt);
    assert!(read_servers_dat(&fx.dir)
        .unwrap_err()
        .contains("多余"));

    let mut wrong_header = gz;
    wrong_header[0] = 0;
    fx.write_dat(&wrong_header);
    assert!(read_servers_dat(&fx.dir).is_err());

    fx.write_dat(&vec![b' '; MAX_SERVERS_DAT_BYTES + 1]);
    assert!(read_servers_dat(&fx.dir)
        .unwrap_err()
        .contains("过大"));
}

#[test]
fn servers_dat_enforces_depth_length_and_entry_limits() {
    let fx = DatFixture::new("limits");

    let mut deep = Vec::new();
    deep.push(TAG_COMPOUND);
    push_nbt_str(&mut deep, "");
    for _ in 0..MAX_NBT_DEPTH + 2 {
        deep.push(TAG_COMPOUND);
        push_nbt_str(&mut deep, "x");
    }
    deep.extend(std::iter::repeat_n(TAG_END, MAX_NBT_DEPTH + 3));
    fx.write_dat(&gzip(&deep));
    assert!(read_servers_dat(&fx.dir)
        .unwrap_err()
        .contains("过深"));

    let mut long_list = Vec::new();
    long_list.push(TAG_COMPOUND);
    push_nbt_str(&mut long_list, "");
    long_list.push(TAG_LIST);
    push_nbt_str(&mut long_list, "servers");
    long_list.push(TAG_COMPOUND);
    long_list.extend_from_slice(
        &i32::try_from(MAX_NBT_LIST_LEN + 1)
            .expect("长度越界")
            .to_be_bytes(),
    );
    fx.write_dat(&long_list);
    assert!(read_servers_dat(&fx.dir)
        .unwrap_err()
        .contains("过长"));

    let many = vec![TestServer::new("s", "s.example.test"); MAX_SERVERS + 1];
    fx.write_dat(&build_servers_nbt(&many));
    assert!(read_servers_dat(&fx.dir)
        .unwrap_err()
        .contains("过多"));

    let empty_root = [TAG_COMPOUND, 0, 0, TAG_END];
    fx.write_dat(&empty_root);
    assert!(read_servers_dat(&fx.dir)
        .unwrap_err()
        .contains("缺少 servers"));

    let mut wrong_type = Vec::new();
    wrong_type.push(TAG_COMPOUND);
    push_nbt_str(&mut wrong_type, "");
    wrong_type.push(TAG_INT);
    push_nbt_str(&mut wrong_type, "servers");
    wrong_type.extend_from_slice(&0i32.to_be_bytes());
    wrong_type.push(TAG_END);
    fx.write_dat(&wrong_type);
    assert!(read_servers_dat(&fx.dir)
        .unwrap_err()
        .contains("不是列表"));
}

#[test]
fn servers_dat_ignores_invalid_or_oversized_icon_dimensions() {
    let fx = DatFixture::new("icons");
    let mut fake_png = vec![0u8; 24];
    fake_png[..8].copy_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
    fake_png[8..12].copy_from_slice(&13u32.to_be_bytes());
    fake_png[12..16].copy_from_slice(b"IHDR");
    fake_png[16..20].copy_from_slice(&512u32.to_be_bytes());
    fake_png[20..24].copy_from_slice(&64u32.to_be_bytes());
    use base64::Engine;
    let big_icon = base64::engine::general_purpose::STANDARD.encode(&fake_png);
    let nbt = build_servers_nbt(&[
        TestServer {
            name: Some("大图标"),
            ip: Some("big.example.test"),
            hidden: false,
            icon: Some(big_icon.as_str()),
        },
        TestServer::new("正常", "ok.example.test"),
    ]);
    fx.write_dat(&gzip(&nbt));
    let list = read_servers_dat(&fx.dir).unwrap();
    assert_eq!(list.len(), 2);
    assert_eq!(list[0].icon, None);
    assert_eq!(list[1].icon, None);
}

#[test]
#[ignore = "只读冒烟：设置 GLAZE_TEST_SERVERS_DIR 与 GLAZE_TEST_SERVER_COUNT 后手动运行"]
fn servers_dat_readonly_smoke_matches_expected_count() {
    let Some(dir) = std::env::var_os("GLAZE_TEST_SERVERS_DIR") else {
        return;
    };
    if dir.is_empty() {
        return;
    }
    let expected: usize = std::env::var("GLAZE_TEST_SERVER_COUNT")
        .expect("需要设置 GLAZE_TEST_SERVER_COUNT")
        .parse()
        .expect("GLAZE_TEST_SERVER_COUNT 应为整数");
    let entries = read_servers_dat(Path::new(&dir)).expect("读取只读 servers.dat 失败");
    assert_eq!(entries.len(), expected, "解析条数与 GLAZE_TEST_SERVER_COUNT 不一致");
}

// ---------------------------------------------------------------------------
// 合成 loopback 状态服务器
// ---------------------------------------------------------------------------

fn test_varint(value: i32) -> Vec<u8> {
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

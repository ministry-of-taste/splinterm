use std::{
    fs,
    os::unix::{
        fs::{PermissionsExt, symlink},
        net::UnixListener,
    },
    path::PathBuf,
    process::{Command, Stdio},
    time::{SystemTime, UNIX_EPOCH},
};

const RELAY: &str = env!("CARGO_BIN_EXE_splinterm-relay");

fn test_directory(label: &str) -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "relay-{label:.12}-{}-{nonce:x}",
        std::process::id()
    ));
    fs::create_dir(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    path
}

fn output_for(socket: &PathBuf) -> std::process::Output {
    Command::new(RELAY)
        .arg("--stdio")
        .env("SPLINTERM_SOCKET", socket)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap()
}

#[test]
fn invalid_invocation_and_unsafe_sockets_fail_on_stderr_only() {
    let invocation = Command::new(RELAY).output().unwrap();
    assert_eq!(invocation.status.code(), Some(2));
    assert!(invocation.stdout.is_empty());
    assert!(String::from_utf8_lossy(&invocation.stderr).contains("usage:"));

    let graphical = Command::new(RELAY)
        .arg("--graphical-stdio")
        .env("SPLINTERM_SOCKET", "/nonexistent/daemon.sock")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert_eq!(graphical.status.code(), Some(1));
    assert!(graphical.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&graphical.stderr).contains("closed before Hello"),
        "graphical mode was not selected exactly"
    );

    let directory = test_directory("unsafe-parent");
    let socket = directory.join("daemon.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)).unwrap();
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o755)).unwrap();
    let unsafe_parent = output_for(&socket);
    assert_eq!(unsafe_parent.status.code(), Some(1));
    assert!(unsafe_parent.stdout.is_empty());
    assert!(String::from_utf8_lossy(&unsafe_parent.stderr).contains("owner-only"));
    drop(listener);
    fs::remove_dir_all(&directory).unwrap();

    let directory = test_directory("unsafe-endpoint");
    let socket = directory.join("daemon.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o660)).unwrap();
    let unsafe_endpoint = output_for(&socket);
    assert_eq!(unsafe_endpoint.status.code(), Some(1));
    assert!(unsafe_endpoint.stdout.is_empty());
    assert!(String::from_utf8_lossy(&unsafe_endpoint.stderr).contains("owner-only Unix socket"));
    drop(listener);
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn symlinked_parent_and_endpoint_are_rejected() {
    let directory = test_directory("symlinks");
    let real = directory.join("real");
    fs::create_dir(&real).unwrap();
    fs::set_permissions(&real, fs::Permissions::from_mode(0o700)).unwrap();
    let socket = real.join("daemon.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)).unwrap();

    let linked_parent = directory.join("linked");
    symlink(&real, &linked_parent).unwrap();
    let parent_result = output_for(&linked_parent.join("daemon.sock"));
    assert_eq!(parent_result.status.code(), Some(1));
    assert!(parent_result.stdout.is_empty());
    assert!(String::from_utf8_lossy(&parent_result.stderr).contains("symlinks"));

    let linked_endpoint = real.join("linked.sock");
    symlink(&socket, &linked_endpoint).unwrap();
    let endpoint_result = output_for(&linked_endpoint);
    assert_eq!(endpoint_result.status.code(), Some(1));
    assert!(endpoint_result.stdout.is_empty());
    assert!(String::from_utf8_lossy(&endpoint_result.stderr).contains("Unix socket"));

    drop(listener);
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn relative_and_dot_component_paths_are_rejected() {
    for path in [
        PathBuf::from("relative.sock"),
        PathBuf::from("/tmp/../tmp/relay.sock"),
    ] {
        let output = output_for(&path);
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        assert!(String::from_utf8_lossy(&output.stderr).contains("absolute and normalized"));
    }
}

#[test]
fn raw_stdio_never_opens_image_content_socket_and_graphical_stdio_negotiates_v2_keepalive() {
    use std::io::{Read, Write};

    // 1. Raw `--stdio` never touches `<socket>.content`: if only `.content` exists,
    //    `--stdio` fails immediately trying to inspect the control socket.
    let directory = test_directory("raw-no-img");
    let control = directory.join("splinterd.sock");
    let image = splinterm_relay::image_socket_path(&control);
    let image_listener = UnixListener::bind(&image).unwrap();
    fs::set_permissions(&image, fs::Permissions::from_mode(0o600)).unwrap();
    let raw = output_for(&control);
    assert_eq!(raw.status.code(), Some(1));
    assert!(raw.stdout.is_empty());
    assert!(String::from_utf8_lossy(&raw.stderr).contains("daemon socket endpoint"));
    drop(image_listener);
    fs::remove_dir_all(&directory).unwrap();

    // 2. `--graphical-stdio` negotiates SPGR v2 and answers KeepalivePing over process stdio.
    let mut child = Command::new(RELAY)
        .arg("--graphical-stdio")
        .env("SPLINTERM_SOCKET", "/nonexistent/daemon.sock")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();

    // Send SPGR v2 Hello advertising range 1..=2.
    let mut hello = Vec::with_capacity(20);
    hello.extend_from_slice(b"SPGR");
    hello.extend_from_slice(&2_u16.to_be_bytes());
    hello.push(1);
    hello.push(0);
    hello.extend_from_slice(&0_u32.to_be_bytes());
    hello.extend_from_slice(&4_u32.to_be_bytes());
    hello.extend_from_slice(&1_u16.to_be_bytes());
    hello.extend_from_slice(&2_u16.to_be_bytes());
    stdin.write_all(&hello).unwrap();
    stdin.flush().unwrap();

    let mut ack = [0_u8; 16];
    stdout.read_exact(&mut ack).unwrap();
    assert_eq!(&ack[..4], b"SPGR");
    assert_eq!(u16::from_be_bytes([ack[4], ack[5]]), 2);
    assert_eq!(ack[6], 2); // HelloAck
    assert_eq!(ack[7], 0);
    assert_eq!(u32::from_be_bytes([ack[8], ack[9], ack[10], ack[11]]), 0);
    assert_eq!(u32::from_be_bytes([ack[12], ack[13], ack[14], ack[15]]), 0);

    // Send SPGR v2 KeepalivePing with nonce and verify exact matching KeepalivePong.
    let nonce: u64 = 0x1122_3344_5566_7788;
    let mut probe = Vec::with_capacity(24);
    probe.extend_from_slice(b"SPGR");
    probe.extend_from_slice(&2_u16.to_be_bytes());
    probe.push(11); // KeepalivePing
    probe.push(0);
    probe.extend_from_slice(&0_u32.to_be_bytes());
    probe.extend_from_slice(&8_u32.to_be_bytes());
    probe.extend_from_slice(&nonce.to_be_bytes());
    stdin.write_all(&probe).unwrap();
    stdin.flush().unwrap();

    let mut reply = [0_u8; 24];
    stdout.read_exact(&mut reply).unwrap();
    assert_eq!(&reply[..4], b"SPGR");
    assert_eq!(u16::from_be_bytes([reply[4], reply[5]]), 2);
    assert_eq!(reply[6], 12); // KeepalivePong
    assert_eq!(reply[7], 0);
    assert_eq!(
        u32::from_be_bytes([reply[8], reply[9], reply[10], reply[11]]),
        0
    );
    assert_eq!(
        u32::from_be_bytes([reply[12], reply[13], reply[14], reply[15]]),
        8
    );
    assert_eq!(u64::from_be_bytes(reply[16..24].try_into().unwrap()), nonce);

    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success());
}

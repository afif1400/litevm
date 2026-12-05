//! A benign stand-in for target/release/sandbox that answers the framed RPC with forged
//! patches, so the CLI's host-side verification can be exercised end to end. Installed as
//! krun-bridge it is a bridge that stalls the startup handshake.
use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};

fn read_frame(s: &mut UnixStream) -> Vec<u8> {
    let mut n = [0; 4];
    s.read_exact(&mut n).unwrap();
    let mut buf = vec![0; u32::from_be_bytes(n) as usize];
    s.read_exact(&mut buf).unwrap();
    buf
}

fn reply(s: &mut UnixStream, code: u32, out: &[u8]) {
    s.write_all(&code.to_be_bytes()).unwrap();
    for frame in [out, b""] {
        s.write_all(&(frame.len() as u32).to_be_bytes()).unwrap();
        s.write_all(frame).unwrap();
    }
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args[0].ends_with("/krun-bridge") {
        // Installed under the bridge's name: connect, never send the greeting, and hold
        // the socket until killed.
        let _held = UnixStream::connect(&args[1]).unwrap();
        eprintln!("{}", std::process::id());
        std::thread::sleep(std::time::Duration::from_secs(120));
        return;
    }
    match args[1].as_str() {
        "machine-branch" => std::fs::create_dir_all(&args[3]).unwrap(),
        "machine-start" => serve(&args[3], &std::env::var("MOCK_MODE").unwrap()),
        _ => {}
    }
}

fn serve(sock: &str, mode: &str) {
    let listener = UnixListener::bind(sock).unwrap();
    for conn in listener.incoming() {
        let mut conn = conn.unwrap();
        let req = read_frame(&mut conn);
        if req == b"\0workspace-stop-v1" {
            reply(&mut conn, 0, b"");
            std::process::exit(0);
        }
        let out: Vec<u8> = if req.starts_with(b"\0deadline-ms-v1\0") {
            Vec::new()
        } else if contains(&req, b"git write-tree") && contains(&req, b"git add") {
            if mode == "bad_hex" { b"not-a-valid-sha1\n".to_vec() } else { [[b'1'; 40].as_slice(), b"\n"].concat() }
        } else if contains(&req, b"git diff --cached") {
            match mode {
                "empty_mismatch" => Vec::new(),
                "traversal" => b"diff --git a/../escape b/../escape\nnew file mode 100644\nindex 0000000000000000000000000000000000000000..e69de29bb2d1d6434b8b29ae775ad8c2e48c5391\n".to_vec(),
                _ => b"diff --git a/old.txt b/old.txt\nindex 6827c85c9be7f29d18b4238867010c324a5e4d23..d00491fd7e5bb6fa28c517a0bb32b8b506539d4d 100644\n--- a/old.txt\n+++ b/old.txt\n@@ -1 +1 @@\n-committed\n+1\n".to_vec(),
            }
        } else {
            Vec::new()
        };
        reply(&mut conn, 0, &out);
    }
}

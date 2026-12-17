//! End-to-end security hardening & deterministic fuzz smoke tests (Steg 4).

use slop_ipc::{BrokerRequest, BrokerResponse, BrowserToRenderer, Decode, MediaRequest, MediaResponse, RendererToBrowser};
use slop_net::{Client, vault};
use slop_url::Url;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn slopbrowse_bin() -> &'static str {
    env!("CARGO_BIN_EXE_slopbrowse")
}

/// Deterministic xorshift64 PRNG so fuzz smoke tests are 100% reproducible.
struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn fill(&mut self, buf: &mut [u8]) {
        for b in buf.iter_mut() {
            *b = (self.next_u64() & 0xff) as u8;
        }
    }
}

#[test]
fn deterministic_fuzz_smoke_ipc_html_css_url_image_wasm_never_panic() {
    let mut rng = Rng(0x510b_b405_cafe_d00d);

    // 1. IPC binary decoder fuzzing (including forged huge lengths & random discriminants).
    let crafted_ipc: &[&[u8]] = &[
        &[],
        &[0xff],
        &[0, 0xff, 0xff, 0xff, 0xff],
        &[18, 0xff, 0xff, 0xff, 0x7f],
        &[25, 0xff, 0xff, 0xff, 0xff, 0x00, 0x01],
    ];
    for &sample in crafted_ipc {
        let _ = BrowserToRenderer::from_bytes(sample);
        let _ = RendererToBrowser::from_bytes(sample);
        let _ = BrokerRequest::from_bytes(sample);
        let _ = BrokerResponse::from_bytes(sample);
        let _ = MediaRequest::from_bytes(sample);
        let _ = MediaResponse::from_bytes(sample);
    }
    let mut buf = vec![0u8; 256];
    for i in 0..1000 {
        let len = (rng.next_u64() as usize) % (buf.len() + 1);
        rng.fill(&mut buf[..len]);
        if i % 5 == 0 && len >= 5 {
            // Bias toward valid outer discriminants with random inner payloads.
            buf[0] %= 26;
        }
        let slice = &buf[..len];
        let _ = BrowserToRenderer::from_bytes(slice);
        let _ = RendererToBrowser::from_bytes(slice);
        let _ = BrokerRequest::from_bytes(slice);
        let _ = BrokerResponse::from_bytes(slice);
        let _ = MediaRequest::from_bytes(slice);
        let _ = MediaResponse::from_bytes(slice);
    }

    // 2. HTML, CSS, URL, Image, Wasm parsers on random & adversarial inputs.
    let seed_strings = [
        "<<<>>><<<script><iframe sandbox='allow-scripts'><svg><style>{{{{",
        "https://user:pass@xn--80ak6aa92e.com:99999/../../%ff%fe\u{202E}",
        "@import url('javascript:alert(1)'); :not(:has(:is(a,b,c))) { color: rgb(999999, -1, 0); }",
        "<?xml version='1.0'?><!DOCTYPE a [<!ENTITY b 'ccc'>]><a>&b;</a>",
    ];
    for s in seed_strings {
        let _ = slop_html::parse(s);
        let _ = slop_html::parse_xml(s);
        let _ = slop_css::parse_stylesheet(s);
        let _ = Url::parse(s);
    }

    for _ in 0..500 {
        let len = (rng.next_u64() as usize) % 192;
        rng.fill(&mut buf[..len]);
        let _ = slop_image::decode(&buf[..len]);
        let _ = slop_wasm::Module::new(&buf[..len]);
        let lossy = String::from_utf8_lossy(&buf[..len]);
        let _ = slop_html::parse(&lossy);
        let _ = slop_css::parse_stylesheet(&lossy);
        let _ = Url::parse(&lossy);
    }
}

#[test]
fn persistent_cookie_storage_is_encrypted_at_rest_and_tamper_evident() {
    let dir = std::env::temp_dir().join(format!("slop-enc-cookies-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let cookie_file = dir.join("cookies.tsv");

    let bank_url = Url::parse("https://bank.example/login").unwrap();
    let client1 = Client::new().with_cookie_file(&cookie_file);
    client1.set_cookie(&bank_url, "bank_auth=SUPER_SECRET_SESSION_987654; Max-Age=86400; Secure");

    let on_disk = std::fs::read_to_string(&cookie_file).expect("read encrypted cookie file");
    assert!(on_disk.starts_with(vault::VAULT_HEADER), "cookie file must use encrypted SLOPV1 vault format");
    assert!(!on_disk.contains("SUPER_SECRET_SESSION_987654"), "cookie secret must NEVER be plaintext on disk");
    assert!(!on_disk.contains("bank.example"), "cookie hostnames must NEVER be plaintext on disk");

    // Reloading with a fresh Client decrypts transparently.
    let client2 = Client::new().with_cookie_file(&cookie_file);
    assert!(
        client2.cookies_for(&bank_url).contains("bank_auth=SUPER_SECRET_SESSION_987654"),
        "fresh client should decrypt persisted cookie"
    );

    // Tampering with the encrypted file causes Poly1305 verification to reject it.
    let mut tampered = on_disk.clone();
    tampered.push_str("00");
    std::fs::write(&cookie_file, tampered).unwrap();
    let client3 = Client::new().with_cookie_file(&cookie_file);
    assert!(
        client3.cookies_for(&bank_url).is_empty(),
        "tampered encrypted cookie file must be rejected"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn default_mode_runs_out_of_process_and_honors_referrer_policy_no_referrer() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
    let addr = listener.local_addr().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);
    let saw_subresource_referer: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let saw_ref_srv = Arc::clone(&saw_subresource_referer);

    let server = std::thread::spawn(move || {
        listener.set_nonblocking(true).ok();
        while !stop_srv.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut s, _)) => {
                    let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut buf = [0u8; 4096];
                    let n = s.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req.lines().next().and_then(|l| l.split_whitespace().nth(1)).unwrap_or("/");
                    if path == "/check" {
                        let ref_hdr = req
                            .lines()
                            .find(|l| l.to_ascii_lowercase().starts_with("referer:"))
                            .map(|l| l.to_string());
                        *saw_ref_srv.lock().unwrap() = ref_hdr;
                        let body = "ok";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = s.write_all(resp.as_bytes());
                    } else {
                        let body = r#"<!doctype html>
                        <html><head><style>html,body{margin:0;background:#228833;}</style></head>
                        <body><script>
                          var x = new XMLHttpRequest();
                          x.open('GET', '/check', false);
                          x.send(null);
                        </script></body></html>"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nReferrer-Policy: no-referrer\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = s.write_all(resp.as_bytes());
                    }
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(10)),
                Err(_) => break,
            }
        }
    });

    let out_png = std::env::temp_dir().join(format!("slopbrowse-default-mp-{}.png", std::process::id()));
    let _ = std::fs::remove_file(&out_png);
    let url = format!("http://{addr}/secret-path");

    // Note: NO `--multiprocess` flag passed — multi-process + OS sandbox is now DEFAULT!
    let output = Command::new(slopbrowse_bin())
        .args(["--screenshot", &url, out_png.to_str().unwrap(), "160", "120"])
        .output()
        .expect("run default slopbrowse");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "default screenshot failed: {stderr}");
    assert!(
        stderr.contains("rendered out-of-process (renderer PID "),
        "expected multi-process sandbox to be enabled by default, got: {stderr}"
    );
    assert!(
        saw_subresource_referer.lock().unwrap().is_none(),
        "Referrer-Policy: no-referrer must suppress Referer header, got: {:?}",
        *saw_subresource_referer.lock().unwrap()
    );

    // Also verify `--single-process` cleanly disables out-of-process mode.
    let single_out = Command::new(slopbrowse_bin())
        .args(["--single-process", "--screenshot", &url, out_png.to_str().unwrap(), "160", "120"])
        .output()
        .expect("run --single-process slopbrowse");
    let single_stderr = String::from_utf8_lossy(&single_out.stderr);
    assert!(single_out.status.success(), "--single-process failed: {single_stderr}");
    assert!(
        !single_stderr.contains("rendered out-of-process"),
        "--single-process should run in-process, got: {single_stderr}"
    );

    stop.store(true, Ordering::Relaxed);
    let _ = server.join();
    let _ = std::fs::remove_file(&out_png);
}

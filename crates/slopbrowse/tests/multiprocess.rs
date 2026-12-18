//! End-to-end integration tests for SlopBrowse Step 1 (Multi-process + IPC).
//!
//! These tests launch the real compiled `slopbrowse` binary in
//! `--multiprocess` and `--renderer-process` modes and verify:
//! - Separate OS process isolation (distinct PID)
//! - Brokered HTTP `fetch()`, cookies, and `localStorage` over `slop_ipc`
//! - Zero-copy shared-memory (`memfd` + `SCM_RIGHTS`) framebuffer rendering
//! - Interactive click -> link navigation over IPC
//! - Crash isolation when a renderer process is forcefully killed

use slop_ipc::{
    BrokerRequest, BrokerResponse, BrowserToRenderer, Decode, Encode, Incoming, IpcNetResponse,
    MediaRequest, MediaResponse, RendererToBrowser, ShmRegion, Transport, start_channel, tags,
};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn slopbrowse_bin() -> &'static str {
    env!("CARGO_BIN_EXE_slopbrowse")
}

#[test]
fn out_of_process_screenshot_renders_html_css_js_via_broker() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind local test server");
    let addr = listener.local_addr().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);

    let server = std::thread::spawn(move || {
        listener.set_nonblocking(true).ok();
        while !stop_srv.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req.lines().next().and_then(|l| l.split_whitespace().nth(1)).unwrap_or("/");
                    let (ct, body) = if path == "/color" {
                        ("text/plain", "#00cc44")
                    } else {
                        (
                            "text/html; charset=utf-8",
                            r#"<!doctype html>
                            <html><head><title>Multiprocess Test</title>
                            <style>html,body{margin:0;padding:0;width:100%;height:100%;background:#cc0000;}</style>
                            </head><body>
                            <script>
                              var xhr = new XMLHttpRequest();
                              xhr.open('GET', '/color', false);
                              xhr.send(null);
                              if (xhr.status === 200) {
                                document.body.style.background = xhr.responseText.trim();
                              }
                            </script>
                            </body></html>"#,
                        )
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    let out_png = std::env::temp_dir().join(format!("slopbrowse-mp-test-{}.png", std::process::id()));
    let _ = std::fs::remove_file(&out_png);
    let url = format!("http://{addr}/");

    let output = Command::new(slopbrowse_bin())
        .args(["--multiprocess", "--screenshot", &url, out_png.to_str().unwrap(), "240", "160"])
        .output()
        .expect("run slopbrowse --multiprocess --screenshot");

    stop.store(true, Ordering::Relaxed);
    let _ = server.join();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "slopbrowse failed ({}): stderr={stderr}",
        output.status
    );
    assert!(
        stderr.contains("rendered out-of-process (renderer PID "),
        "expected out-of-process renderer log, got: {stderr}"
    );

    let png_bytes = std::fs::read(&out_png).expect("read screenshot png");
    let _ = std::fs::remove_file(&out_png);
    let img = slop_image::decode(&png_bytes).expect("decode rendered png");
    assert_eq!((img.width, img.height), (240, 160));
    // Center pixel should be #00cc44 set by JS after brokered XHR to /color.
    let idx = ((80 * 240) + 120) * 4;
    let rgb = &img.rgba[idx..idx + 3];
    assert_eq!(rgb, &[0x00, 0xcc, 0x44], "expected JS-updated #00cc44 background, got {rgb:?}");
}

#[cfg(unix)]
#[test]
fn renderer_process_broker_rpcs_shm_click_and_crash_isolation() {
    let mut cmd = Command::new(slopbrowse_bin());
    cmd.arg("--renderer-process");
    let (mut child, transport) = Transport::spawn_child(&mut cmd, "--ipc-fd").expect("spawn renderer");
    let expected_pid = child.id();
    assert_ne!(expected_pid, std::process::id());

    let (tx, rx) = start_channel(transport, "test-broker-ipc").expect("start ipc");

    tx.push(
        tags::BROWSER_TO_RENDERER,
        &BrowserToRenderer::Init {
            width_px: 300,
            height_px: 200,
            scale: 1.0,
            zoom: 1.0,
            text_only_zoom: false,
            scripts_enabled: true,
            session_id: 99,
        }
        .to_bytes(),
    )
    .unwrap();

    tx.push(
        tags::BROWSER_TO_RENDERER,
        &BrowserToRenderer::Navigate {
            navigation_id: 7,
            url: "http://mock.test/".into(),
            reload: false,
            hard: false,
            post: None,
            initiator: None,
        }
        .to_bytes(),
    )
    .unwrap();

    let mut saw_ready_pid = None;
    let mut saw_sandbox = String::new();
    let mut saw_selftest: Option<(bool, String)> = None;
    let mut saw_fetch = false;
    let mut cookies: Vec<(String, String)> = Vec::new();
    let mut ls: HashMap<String, Vec<(String, String)>> = HashMap::new();
    let mut shm_map: HashMap<u64, ShmRegion> = HashMap::new();
    let mut last_frame_rgb: Option<[u8; 3]> = None;
    let mut loaded_title: Option<String> = None;
    let mut clicked = false;
    let mut nav_request: Option<String> = None;

    let html = r#"<!doctype html>
    <html><head><title>Broker OK</title>
    <style>html,body{margin:0;padding:0;background:#1144ee;}a{display:block;width:280px;height:180px;background:#1144ee;}</style>
    </head><body>
      <a id="go" href="http://mock.test/next">Next</a>
      <script>
        document.cookie = "session=abc123";
        localStorage.setItem("answer", "42");
        console.log("hello-from-renderer");
      </script>
    </body></html>"#;

    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        let rem = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(rem) {
            Ok(Incoming::RpcRequest { req_id, tag: tags::BROKER_RPC, payload }) => {
                let req = BrokerRequest::from_bytes(&payload).expect("decode BrokerRequest");
                let resp = match req {
                    BrokerRequest::NetFetch(r) => {
                        saw_fetch = true;
                        BrokerResponse::NetFetch(Ok(IpcNetResponse {
                            url: r.url,
                            status: 200,
                            reason: "OK".into(),
                            headers: vec![("Content-Type".into(), "text/html; charset=utf-8".into())],
                            body: html.as_bytes().to_vec(),
                        }))
                    }
                    BrokerRequest::CookieGet { .. } => BrokerResponse::CookieValue(String::new()),
                    BrokerRequest::CookieSet { url, header } => {
                        cookies.push((url, header));
                        BrokerResponse::Ok
                    }
                    BrokerRequest::LocalStorageGetAll { origin } => {
                        BrokerResponse::LocalStorageEntries(ls.get(&origin).cloned().unwrap_or_default())
                    }
                    BrokerRequest::LocalStorageSet { origin, key, value } => {
                        ls.entry(origin).or_default().push((key, value));
                        BrokerResponse::Ok
                    }
                    _ => BrokerResponse::Ok,
                };
                tx.reply(req_id, tags::BROKER_RPC, &resp.to_bytes()).unwrap();
            }
            Ok(Incoming::Push { tag: tags::RENDERER_TO_BROWSER, payload, fd }) => {
                let ev = RendererToBrowser::from_bytes(&payload).expect("decode RendererToBrowser");
                match ev {
                    RendererToBrowser::Ready { pid, sandbox } => {
                        saw_ready_pid = Some(pid);
                        saw_sandbox = sandbox;
                        // Ask the live renderer child to execute its in-process OS sandbox self-test.
                        tx.push(tags::BROWSER_TO_RENDERER, &BrowserToRenderer::RunSandboxSelfTest.to_bytes()).unwrap();
                    }
                    RendererToBrowser::SandboxSelfTestResult { ok, detail } => {
                        saw_selftest = Some((ok, detail));
                        if nav_request.is_some() {
                            break;
                        }
                    }
                    RendererToBrowser::FrameReady { shm_id, width, height, .. } => {
                        let bytes = (width as usize) * (height as usize) * 4;
                        if let Some(owned) = fd {
                            shm_map.insert(shm_id, ShmRegion::from_fd(owned, bytes).expect("map shm"));
                        }
                        if let Some(region) = shm_map.get(&shm_id) {
                            // Sample pixel (50, 50) encoded as little-endian 0x00RRGGBB.
                            let off = (50 * width as usize + 50) * 4;
                            let px = u32::from_le_bytes(region.as_slice()[off..off + 4].try_into().unwrap());
                            last_frame_rgb = Some([((px >> 16) & 0xff) as u8, ((px >> 8) & 0xff) as u8, (px & 0xff) as u8]);
                        }
                    }
                    RendererToBrowser::LoadFinished { ok, title, .. } => {
                        assert!(ok);
                        loaded_title = title;
                        if !clicked {
                            clicked = true;
                            tx.push(
                                tags::BROWSER_TO_RENDERER,
                                &BrowserToRenderer::Click { x_css: 40.0, y_css: 40.0, button: 0, modifiers: 0 }.to_bytes(),
                            )
                            .unwrap();
                        }
                    }
                    RendererToBrowser::NavigateRequest { url, .. } => {
                        nav_request = Some(url);
                        if saw_selftest.is_some() {
                            break;
                        }
                    }
                    _ => {}
                }
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }

    assert_eq!(saw_ready_pid, Some(expected_pid));
    #[cfg(target_os = "linux")]
    {
        assert!(saw_sandbox.contains("no_new_privs"), "expected no_new_privs in sandbox report: {saw_sandbox}");
        assert!(saw_sandbox.contains("seccomp_bpf"), "expected seccomp_bpf in sandbox report: {saw_sandbox}");
        assert!(saw_sandbox.contains("landlock"), "expected landlock in sandbox report: {saw_sandbox}");
        assert_eq!(
            saw_selftest.as_ref().map(|(ok, _)| *ok),
            Some(true),
            "live renderer OS sandbox self-test failed: {saw_selftest:?}"
        );
    }
    assert!(saw_fetch, "renderer must fetch via browser broker");
    assert_eq!(loaded_title.as_deref(), Some("Broker OK"));
    assert_eq!(last_frame_rgb, Some([0x11, 0x44, 0xee]), "expected #1144ee pixels in shared memory");
    assert!(cookies.iter().any(|(_, h)| h.contains("session=abc123")), "expected brokered cookie set: {cookies:?}");
    assert!(
        ls.get("http://mock.test").is_some_and(|e| e.iter().any(|(k, v)| k == "answer" && v == "42")),
        "expected brokered localStorage set: {ls:?}"
    );
    assert_eq!(nav_request.as_deref(), Some("http://mock.test/next"));

    // Crash isolation: kill the renderer forcefully and ensure the IPC channel closes cleanly.
    child.kill().expect("kill renderer");
    let _ = child.wait();
    let disconnect_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < disconnect_deadline {
        if tx.is_closed() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(tx.is_closed(), "browser IPC channel should detect renderer crash immediately");
}

#[test]
fn site_isolation_orb_blocks_cross_site_sensitive_subresources_in_live_renderer() {
    let listener_a = TcpListener::bind("127.0.0.1:0").expect("bind site A");
    let addr_a = listener_a.local_addr().unwrap();
    let listener_b = TcpListener::bind("127.0.0.1:0").expect("bind site B");
    let addr_b = listener_b.local_addr().unwrap();
    let stop = Arc::new(AtomicBool::new(false));

    let stop_a = Arc::clone(&stop);
    let page_a = format!(
        r#"<!doctype html>
        <html><head><title>ORB Test</title>
        <style>html,body{{margin:0;padding:0;width:100%;height:100%;background:#dd0000;}}</style>
        </head><body>
        <script>
          function tryGet(url) {{
            try {{
              var x = new XMLHttpRequest();
              x.open('GET', url, false);
              x.send(null);
              return x.status === 200 ? x.responseText : ('BLOCKED:' + x.status);
            }} catch (e) {{
              return 'BLOCKED:ERR';
            }}
          }}
          var r1 = tryGet('http://{addr_b}/secret.json');
          var r2 = tryGet('http://{addr_b}/secret.html');
          var r3 = tryGet('http://{addr_b}/public.json');
          var blocked1 = r1.indexOf('TOP_SECRET') === -1;
          var blocked2 = r2.indexOf('BANK_PAGE') === -1;
          var allowed3 = r3.indexOf('PUBLIC_OK') !== -1;
          if (blocked1 && blocked2 && allowed3) {{
            document.body.style.background = '#00bb33';
          }}
        </script>
        </body></html>"#
    );
    let srv_a = std::thread::spawn(move || {
        listener_a.set_nonblocking(true).ok();
        while !stop_a.load(Ordering::Relaxed) {
            match listener_a.accept() {
                Ok((mut s, _)) => {
                    let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut buf = [0u8; 2048];
                    let _ = s.read(&mut buf);
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        page_a.len(),
                        page_a
                    );
                    let _ = s.write_all(resp.as_bytes());
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(10)),
                Err(_) => break,
            }
        }
    });

    let stop_b = Arc::clone(&stop);
    let srv_b = std::thread::spawn(move || {
        listener_b.set_nonblocking(true).ok();
        while !stop_b.load(Ordering::Relaxed) {
            match listener_b.accept() {
                Ok((mut s, _)) => {
                    let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut buf = [0u8; 2048];
                    let n = s.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req.lines().next().and_then(|l| l.split_whitespace().nth(1)).unwrap_or("/");
                    let (ct, extra, body) = match path {
                        "/secret.json" => ("application/json", "", r#"{"token":"TOP_SECRET"}"#),
                        "/secret.html" => ("text/html", "", "<!doctype html><html><body>BANK_PAGE</body></html>"),
                        "/public.json" => ("application/json", "Access-Control-Allow-Origin: *\r\n", r#"{"status":"PUBLIC_OK"}"#),
                        _ => ("text/plain", "", "not found"),
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = s.write_all(resp.as_bytes());
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(10)),
                Err(_) => break,
            }
        }
    });

    let out_png = std::env::temp_dir().join(format!("slopbrowse-orb-test-{}.png", std::process::id()));
    let _ = std::fs::remove_file(&out_png);
    let url = format!("http://{addr_a}/");

    let output = Command::new(slopbrowse_bin())
        .args(["--multiprocess", "--screenshot", &url, out_png.to_str().unwrap(), "200", "120"])
        .output()
        .expect("run slopbrowse ORB test");

    stop.store(true, Ordering::Relaxed);
    let _ = srv_a.join();
    let _ = srv_b.join();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "slopbrowse ORB test failed: {stderr}");
    let png_bytes = std::fs::read(&out_png).expect("read ORB screenshot");
    let _ = std::fs::remove_file(&out_png);
    let img = slop_image::decode(&png_bytes).expect("decode ORB png");
    let idx = ((60 * 200) + 100) * 4;
    let rgb = &img.rgba[idx..idx + 3];
    assert_eq!(rgb, &[0x00, 0xbb, 0x33], "expected ORB to block cross-site HTML/JSON and allow ACAO:* JSON, got {rgb:?}");
}

#[cfg(unix)]
#[test]
fn cross_site_iframe_spawns_oopif_and_renderer_has_no_direct_codec_or_gl_libs() {
    let mut parent_cmd = Command::new(slopbrowse_bin());
    parent_cmd.arg("--renderer-process");
    let (mut parent_child, parent_transport) = Transport::spawn_child(&mut parent_cmd, "--ipc-fd").expect("spawn parent renderer");
    let parent_pid = parent_child.id();

    let (ptx, prx) = start_channel(parent_transport, "test-oopif-parent").expect("start parent ipc");
    ptx.push(
        tags::BROWSER_TO_RENDERER,
        &BrowserToRenderer::Init {
            width_px: 300,
            height_px: 200,
            scale: 1.0,
            zoom: 1.0,
            text_only_zoom: false,
            scripts_enabled: true,
            session_id: 1,
        }
        .to_bytes(),
    )
    .unwrap();
    ptx.push(
        tags::BROWSER_TO_RENDERER,
        &BrowserToRenderer::Navigate {
            navigation_id: 1,
            url: "http://site-a.test/".into(),
            reload: false,
            hard: false,
            post: None,
            initiator: None,
        }
        .to_bytes(),
    )
    .unwrap();

    let parent_html = r#"<!doctype html>
    <html><head><style>html,body{margin:0;padding:0;background:#eeeeee;}</style></head>
    <body><iframe src="http://site-b.test/frame" width="180" height="120" style="border:0;display:block;margin:0;padding:0;"></iframe></body>
    </html>"#;

    let mut oopif_child: Option<std::process::Child> = None;
    let mut oopif_pid: Option<u32> = None;
    let mut parent_shm: HashMap<u64, ShmRegion> = HashMap::new();
    let mut composited_oopif_rgb: Option<[u8; 3]> = None;

    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        let rem = deadline.saturating_duration_since(Instant::now());
        match prx.recv_timeout(rem) {
            Ok(Incoming::RpcRequest { req_id, tag: tags::BROKER_RPC, payload }) => {
                let req = BrokerRequest::from_bytes(&payload).unwrap();
                match req {
                    BrokerRequest::NetFetch(r) => {
                        let resp = BrokerResponse::NetFetch(Ok(IpcNetResponse {
                            url: r.url,
                            status: 200,
                            reason: "OK".into(),
                            headers: vec![("Content-Type".into(), "text/html; charset=utf-8".into())],
                            body: parent_html.as_bytes().to_vec(),
                        }));
                        ptx.reply(req_id, tags::BROKER_RPC, &resp.to_bytes()).unwrap();
                    }
                    BrokerRequest::OopifSpawn { url, width, height, scripts, .. } => {
                        assert_eq!(url, "http://site-b.test/frame");
                        let mut ccmd = Command::new(slopbrowse_bin());
                        ccmd.arg("--renderer-process");
                        let (cchild, ctransport) = Transport::spawn_child(&mut ccmd, "--ipc-fd").expect("spawn oopif child");
                        let cpid = cchild.id();
                        oopif_pid = Some(cpid);
                        oopif_child = Some(cchild);

                        let (ctx, crx) = start_channel(ctransport, "test-oopif-child").expect("start child ipc");
                        ctx.push(
                            tags::BROWSER_TO_RENDERER,
                            &BrowserToRenderer::Init {
                                width_px: width,
                                height_px: height,
                                scale: 1.0,
                                zoom: 1.0,
                                text_only_zoom: false,
                                scripts_enabled: scripts,
                                session_id: 1,
                            }
                            .to_bytes(),
                        )
                        .unwrap();
                        ctx.push(
                            tags::BROWSER_TO_RENDERER,
                            &BrowserToRenderer::Navigate {
                                navigation_id: 1,
                                url: url.clone(),
                                reload: false,
                                hard: false,
                                post: None,
                                initiator: None,
                            }
                            .to_bytes(),
                        )
                        .unwrap();

                        let ptx_fwd = ptx.clone();
                        std::thread::spawn(move || {
                            let child_html = r#"<!doctype html><html><head><style>html,body{margin:0;padding:0;width:100%;height:100%;background:#0077ff;}</style></head><body></body></html>"#;
                            let mut cshm: HashMap<u64, ShmRegion> = HashMap::new();
                            while let Ok(cmsg) = crx.recv() {
                                match cmsg {
                                    Incoming::RpcRequest { req_id, tag: tags::BROKER_RPC, payload } => {
                                        let creq = BrokerRequest::from_bytes(&payload).unwrap();
                                        let cresp = match creq {
                                            BrokerRequest::NetFetch(nr) => BrokerResponse::NetFetch(Ok(IpcNetResponse {
                                                url: nr.url,
                                                status: 200,
                                                reason: "OK".into(),
                                                headers: vec![("Content-Type".into(), "text/html".into())],
                                                body: child_html.as_bytes().to_vec(),
                                            })),
                                            _ => BrokerResponse::Ok,
                                        };
                                        let _ = ctx.reply(req_id, tags::BROKER_RPC, &cresp.to_bytes());
                                    }
                                    Incoming::Push { tag: tags::RENDERER_TO_BROWSER, payload, fd } => {
                                        if let Ok(RendererToBrowser::FrameReady { shm_id, width, height, .. }) = RendererToBrowser::from_bytes(&payload) {
                                            let bytes = (width as usize) * (height as usize) * 4;
                                            if let Some(owned) = fd {
                                                cshm.insert(shm_id, ShmRegion::from_fd(owned, bytes).unwrap());
                                            }
                                            if let Some(reg) = cshm.get(&shm_id) {
                                                let mut rgba = vec![0u8; bytes];
                                                for (dst, ch) in rgba.chunks_exact_mut(4).zip(reg.as_slice()[..bytes].chunks_exact(4)) {
                                                    let px = u32::from_le_bytes([ch[0], ch[1], ch[2], ch[3]]);
                                                    dst[0] = ((px >> 16) & 0xff) as u8;
                                                    dst[1] = ((px >> 8) & 0xff) as u8;
                                                    dst[2] = (px & 0xff) as u8;
                                                    dst[3] = 255;
                                                }
                                                let _ = ptx_fwd.push(
                                                    tags::BROWSER_TO_RENDERER,
                                                    &BrowserToRenderer::OopifPicture { frame_id: 42, width, height, rgba }.to_bytes(),
                                                );
                                            }
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        });
                        ptx.reply(req_id, tags::BROKER_RPC, &BrokerResponse::OopifSpawned(Ok(42)).to_bytes()).unwrap();
                    }
                    _ => {
                        ptx.reply(req_id, tags::BROKER_RPC, &BrokerResponse::Ok.to_bytes()).unwrap();
                    }
                }
            }
            Ok(Incoming::Push { tag: tags::RENDERER_TO_BROWSER, payload, fd }) => {
                if let Ok(RendererToBrowser::FrameReady { shm_id, width, height, .. }) = RendererToBrowser::from_bytes(&payload) {
                    let bytes = (width as usize) * (height as usize) * 4;
                    if let Some(owned) = fd {
                        parent_shm.insert(shm_id, ShmRegion::from_fd(owned, bytes).unwrap());
                    }
                    if let Some(reg) = parent_shm.get(&shm_id) {
                        // Sample pixel (40, 40) inside the 180x120 cross-site iframe.
                        let off = (40 * width as usize + 40) * 4;
                        let px = u32::from_le_bytes(reg.as_slice()[off..off + 4].try_into().unwrap());
                        let rgb = [((px >> 16) & 0xff) as u8, ((px >> 8) & 0xff) as u8, (px & 0xff) as u8];
                        if rgb == [0x00, 0x77, 0xff] {
                            composited_oopif_rgb = Some(rgb);
                            break;
                        }
                    }
                }
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }

    let cpid = oopif_pid.expect("cross-site iframe must trigger OopifSpawn in a separate process");
    assert_ne!(cpid, parent_pid, "OOPIF must run in a distinct OS process from parent renderer");
    assert_ne!(cpid, std::process::id(), "OOPIF must run in a distinct OS process from browser");
    assert_eq!(
        composited_oopif_rgb,
        Some([0x00, 0x77, 0xff]),
        "parent renderer must composite pixels painted by the cross-site OOPIF child process"
    );

    // M3.5: Verify neither sandboxed renderer maps libavcodec or libGL directly.
    #[cfg(target_os = "linux")]
    for pid in [parent_pid, cpid] {
        if let Ok(maps) = std::fs::read_to_string(format!("/proc/{pid}/maps")) {
            assert!(!maps.contains("libavcodec"), "renderer PID {pid} must NOT load libavcodec directly");
            assert!(!maps.contains("libGL.so"), "renderer PID {pid} must NOT load libGL directly");
            assert!(!maps.contains("libvulkan.so"), "renderer PID {pid} must NOT load libvulkan directly");
        }
    }

    let _ = ptx.push(tags::BROWSER_TO_RENDERER, &BrowserToRenderer::Shutdown.to_bytes());
    ptx.shutdown();
    let _ = parent_child.kill();
    let _ = parent_child.wait();
    if let Some(mut c) = oopif_child {
        let _ = c.kill();
        let _ = c.wait();
    }
}

#[cfg(unix)]
#[test]
fn isolated_media_process_runs_sandboxed_and_serves_codec_rpcs() {
    let mut cmd = Command::new(slopbrowse_bin());
    cmd.arg("--media-process");
    let (mut child, transport) = Transport::spawn_child(&mut cmd, "--ipc-fd").expect("spawn media process");
    let media_pid = child.id();
    assert_ne!(media_pid, std::process::id());

    let (tx, rx) = start_channel(transport, "test-media-ipc").expect("start media ipc");
    std::thread::spawn(move || while rx.recv().is_ok() {});

    let call = |req: &MediaRequest| -> MediaResponse {
        let raw = tx.call(tags::MEDIA_RPC, &req.to_bytes()).expect("media rpc call");
        MediaResponse::from_bytes(&raw).expect("decode media response")
    };

    match call(&MediaRequest::Ping) {
        MediaResponse::Ready { pid, sandbox, .. } => {
            assert_eq!(pid, media_pid);
            #[cfg(target_os = "linux")]
            {
                assert!(sandbox.contains("no_new_privs"), "media process missing no_new_privs: {sandbox}");
                assert!(sandbox.contains("landlock"), "media process missing landlock: {sandbox}");
                assert!(sandbox.contains("seccomp_bpf"), "media process missing seccomp_bpf: {sandbox}");
            }
        }
        other => panic!("unexpected Ping reply: {other:?}"),
    }

    match call(&MediaRequest::RunSandboxSelfTest) {
        MediaResponse::SelfTest { ok, detail } => {
            assert!(ok, "media process OS sandbox self-test failed: {detail}");
        }
        other => panic!("unexpected SelfTest reply: {other:?}"),
    }

    assert!(matches!(call(&MediaRequest::Supports { codec: 0 }), MediaResponse::Bool(_)));
    assert!(matches!(call(&MediaRequest::Supports { codec: 1 }), MediaResponse::Bool(_)));
    assert!(matches!(call(&MediaRequest::Shutdown), MediaResponse::Ok));

    tx.shutdown();
    let status = child.wait().expect("wait media process");
    assert!(status.success(), "media process should exit cleanly on Shutdown, got {status}");
}

/// Regression test: pages with >400 chars of server-rendered text + scripts
/// trigger the early `preview` callback in `load()`, which populates
/// `image_sources` and passes initial `<img>` URLs to `preview`. The
/// out-of-process renderer must fetch those preview images and preserve them
/// when `Loaded` replaces the preview (otherwise all initial HTML images remain
/// gray placeholders, as on Wikipedia).
#[test]
fn preview_page_images_load_and_render_out_of_process() {
    // 1x1 solid #0044ff RGB PNG.
    const BLUE_PNG: &[u8] = &[
        137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 2,
        0, 0, 0, 144, 119, 83, 222, 0, 0, 0, 12, 73, 68, 65, 84, 120, 156, 99, 96, 112, 249, 15, 0,
        1, 139, 1, 68, 76, 210, 55, 194, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
    ];
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind local test server");
    let addr = listener.local_addr().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);
    let img_requested = Arc::new(AtomicBool::new(false));
    let img_req_srv = Arc::clone(&img_requested);

    let server = std::thread::spawn(move || {
        listener.set_nonblocking(true).ok();
        let filler = "Wikipedia text filler paragraph. ".repeat(25);
        let html = format!(
            "<!doctype html><html><head><title>Preview Img</title>\
             <style>html,body{{margin:0;padding:0;background:#ffffff;}}img{{display:block;}}</style>\
             </head><body>\
             <img src=\"/blue.png\" width=\"120\" height=\"120\">\
             <p>{filler}</p>\
             <script>document.title = 'Loaded Preview Img';</script>\
             </body></html>"
        );
        while !stop_srv.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req.lines().next().and_then(|l| l.split_whitespace().nth(1)).unwrap_or("/");
                    let (ct, body): (&str, &[u8]) = if path == "/blue.png" {
                        img_req_srv.store(true, Ordering::Relaxed);
                        ("image/png", BLUE_PNG)
                    } else {
                        ("text/html; charset=utf-8", html.as_bytes())
                    };
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(head.as_bytes());
                    let _ = stream.write_all(body);
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    let out_png = std::env::temp_dir().join(format!("slopbrowse-mp-preview-img-{}.png", std::process::id()));
    let _ = std::fs::remove_file(&out_png);
    let url = format!("http://{addr}/");

    let output = Command::new(slopbrowse_bin())
        .args(["--multiprocess", "--screenshot", &url, out_png.to_str().unwrap(), "240", "200"])
        .output()
        .expect("run slopbrowse --multiprocess --screenshot");

    stop.store(true, Ordering::Relaxed);
    let _ = server.join();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "slopbrowse failed: stderr={stderr}");
    assert!(img_requested.load(Ordering::Relaxed), "renderer never fetched /blue.png on preview page");

    let png_bytes = std::fs::read(&out_png).expect("read screenshot png");
    let _ = std::fs::remove_file(&out_png);
    let img = slop_image::decode(&png_bytes).expect("decode rendered png");
    // Center of the 120x120 <img> at (60, 60) must be #0044ff, not a gray placeholder.
    let idx = ((60 * 240) + 60) * 4;
    let rgb = &img.rgba[idx..idx + 3];
    assert_eq!(rgb, &[0x00, 0x44, 0xff], "expected decoded #0044ff image, got {rgb:?}");
}

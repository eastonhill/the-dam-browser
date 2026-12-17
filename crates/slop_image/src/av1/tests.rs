/// Writes the decoder's trace (see `super::trace`) of a temporal unit, for
/// research/images/av1_rewrite.py: `AV1_TRACE=in.obu,in.av1c,out.txt cargo
/// test -p slop_image --lib av1::tests::trace_dump -- --ignored`.
#[test]
#[ignore]
fn trace_dump() {
    let Ok(arg) = std::env::var("AV1_TRACE") else { return };
    let parts: Vec<&str> = arg.split(',').collect();
    let obu = std::fs::read(parts[0]).unwrap();
    let av1c = std::fs::read(parts[1]).unwrap_or_default();
    super::trace::LOG.with(|l| *l.borrow_mut() = Some(Vec::new()));
    let res = super::decode_frame(&av1c, &obu);
    let mut lines = super::trace::LOG.with(|l| l.borrow_mut().take().unwrap());
    let f = res.unwrap();
    let c: Vec<String> = super::cdfs::DEFAULT_DELTA_LF_CDF.iter().map(|v| v.to_string()).collect();
    lines.insert(0, format!("C {}", c.join(" ")));
    lines.insert(1, format!("T {}", f.num_tiles()));
    std::fs::write(parts[2], lines.join("\n") + "\n").unwrap();
}

/// Compares the decoder with reference planes made by
/// research/images/av1_vectors.py:
/// `AV1_VEC=dir cargo test -p slop_image --lib av1::tests -- --ignored`.
#[test]
#[ignore]
fn vectors() {
    let Ok(dir) = std::env::var("AV1_VEC") else { return };
    let filter = std::env::var("AV1_FILTER").unwrap_or_default();
    let mut names: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| {
            let p = e.ok()?.path();
            (p.extension()? == "obu").then(|| p.file_stem().map(|s| s.to_string_lossy().into_owned()))?
        })
        .filter(|n| n.contains(&filter))
        .collect();
    names.sort();
    let mut failed = 0;
    for name in &names {
        let base = std::path::Path::new(&dir).join(name);
        let obu = std::fs::read(base.with_extension("obu")).unwrap();
        let av1c = std::fs::read(base.with_extension("av1c")).unwrap();
        let yuv = std::fs::read(base.with_extension("yuv")).unwrap();
        let nl = yuv.iter().position(|&b| b == b'\n').unwrap();
        let head = String::from_utf8_lossy(&yuv[..nl]).to_string();
        let f: Vec<&str> = head.split(' ').collect();
        let (w, h): (usize, usize) = (f[0].parse().unwrap(), f[1].parse().unwrap());
        let samples: Vec<u16> = yuv[nl + 1..].chunks(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        let t = std::time::Instant::now();
        let res = super::decode_frame(&av1c, &obu).and_then(|f| {
            let h = &f.hdr;
            let mut tools = format!(
                "
    {:?}
    tiles {} sb128 {} qm {} seg {} dq {} dlf {} multi {} cdef {} lr {:?} superres {} grain {} lossless {} intrabc {} intra_only {} lf {:?} txmode {} reduced {}",
                f.stats,
                f.num_tiles(),
                f.seq.use_128x128_superblock,
                h.using_qmatrix,
                h.segmentation_enabled,
                h.delta_q_present,
                h.delta_lf_present,
                h.delta_lf_multi,
                f.cdef_idx.iter().any(|&i| i >= 0),
                h.frame_restoration_type,
                h.use_superres,
                h.film_grain.apply,
                h.coded_lossless,
                h.allow_intrabc,
                h.frame_type == super::INTRA_ONLY_FRAME,
                h.loop_filter_level,
                h.tx_mode,
                h.reduced_tx_set
            );
            if std::env::var("AV1_STATS").is_err() {
                tools.clear();
            }
            f.finish().map(|p| (p, tools))
        });
        let res = res.map(|(p, tools)| {
            print!("{tools}");
            p
        });
        let el = t.elapsed();
        let planes = match res {
            Ok(p) => p,
            Err(e) => {
                println!("{name}: error {e:?}");
                failed += 1;
                continue;
            }
        };
        let (cw, ch) = match f[3] {
            "420" => (w.div_ceil(2), h.div_ceil(2)),
            "422" => (w.div_ceil(2), h),
            "mono" => (0, 0),
            _ => (w, h),
        };
        let mut ok = planes.width as usize == w && planes.height as usize == h;
        let mut msg = String::new();
        let a = (w * h).min(samples.len());
        let b = (a + cw * ch).min(samples.len());
        let refs = [&samples[..a], &samples[a..b], &samples[b..]];
        for (i, (got, want)) in [&planes.y, &planes.u, &planes.v].iter().zip(refs).enumerate() {
            let pw = if i == 0 { w } else { cw };
            if want.is_empty() {
                continue;
            }
            if got.len() != want.len() {
                ok = false;
                msg += &format!(" plane {i}: len {} want {}", got.len(), want.len());
                continue;
            }
            if let Some(pos) = got.iter().zip(want.iter()).position(|(a, b)| a != b) {
                ok = false;
                let bad = got.iter().zip(want.iter()).filter(|(a, b)| a != b).count();
                msg += &format!(
                    " plane {i}: first diff at ({}, {}) got {} want {}, {bad} differ;",
                    pos % pw,
                    pos / pw,
                    got[pos],
                    want[pos]
                );
            }
        }
        println!("{name}: {} {:?}{msg}", if ok { "OK" } else { "FAIL" }, el);
        if !ok {
            failed += 1;
        }
    }
    assert_eq!(failed, 0, "{failed} of {} vectors failed", names.len());
}

fn fnv(planes: &[&[u16]]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for p in planes {
        for s in p.iter() {
            for b in s.to_le_bytes() {
                h = (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3);
            }
        }
    }
    h
}

/// Every AV1 fixture decodes to exactly dav1d's planes (hashes made by
/// research/images/avif_fixtures.py).
#[test]
fn fixtures_match_dav1d() {
    let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data");
    let mut checked = 0;
    for line in include_str!("vectors.txt").lines().filter(|l| !l.starts_with('#') && !l.is_empty()) {
        let f: Vec<&str> = line.split(' ').collect();
        let data = std::fs::read(dir.join(format!("{}.avif", f[0]))).unwrap();
        let (config, item) = crate::heif::primary_coded_item(&data).unwrap();
        let p = super::decode_image(&config, &item).unwrap_or_else(|e| panic!("{}: {e}", f[0]));
        assert_eq!((p.width.to_string(), p.height.to_string(), p.bit_depth.to_string()), (f[1].into(), f[2].into(), f[3].into()), "{}", f[0]);
        let hash = fnv(&[&p.y, &p.u, &p.v]);
        assert_eq!(format!("{hash:016x}"), f[5], "{}: planes differ from dav1d's", f[0]);
        checked += 1;
    }
    assert!(checked >= 20, "only {checked} vectors");
}

/// Decoding speed: `AV1_BENCH=a.avif,b.avif cargo test --release -p
/// slop_image --lib av1::tests::bench -- --ignored --nocapture`.
#[test]
#[ignore]
fn bench() {
    let Ok(paths) = std::env::var("AV1_BENCH") else { return };
    for path in paths.split(',') {
        let data = std::fs::read(path).unwrap();
        let (config, item) = crate::heif::primary_coded_item(&data).unwrap();
        let mut best = [f64::MAX; 3];
        for _ in 0..5 {
            let t = std::time::Instant::now();
            let f = super::decode_frame(&config, &item).unwrap();
            let t1 = t.elapsed().as_secs_f64();
            let _p = f.finish().unwrap();
            let t2 = t.elapsed().as_secs_f64();
            let _img = crate::decode(&data).unwrap();
            let t3 = t.elapsed().as_secs_f64() - t2;
            best = [best[0].min(t1), best[1].min(t2 - t1), best[2].min(t3)];
        }
        println!(
            "{path}: tiles+recon {:.0} ms, post filters {:.0} ms, whole decode to RGBA {:.0} ms",
            best[0] * 1e3,
            best[1] * 1e3,
            best[2] * 1e3
        );
    }
}

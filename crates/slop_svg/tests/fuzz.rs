//! Robustness: rendering mutated SVG documents must never panic (or hang).
//! The mutations are deterministic (a fixed-seed xorshift), so a failure
//! reproduces; set `SLOP_SVG_FUZZ_ROUNDS` for a longer run and
//! `SLOP_SVG_FUZZ_SEED` for different mutations.

use slop_svg::Svg;
use std::panic;

const FIXTURES: &[&str] = &[
    r##"<svg width="40" height="30" viewBox="0 0 40 30" preserveAspectRatio="xMinYMax slice">
      <defs>
        <linearGradient id="g" x1="0" x2="1" gradientTransform="rotate(30)" spreadMethod="reflect"><stop offset="0" stop-color="red"/><stop offset=".5" stop-color="blue" stop-opacity=".5"/></linearGradient>
        <radialGradient id="r" href="#g" fx="0.2" fy="0.3" fr="0.1" gradientUnits="userSpaceOnUse"/>
        <pattern id="p" width="4" height="4" patternUnits="userSpaceOnUse" patternTransform="skewX(10)"><circle cx="2" cy="2" r="1.5" fill="url(#g)"/></pattern>
        <clipPath id="c" clipPathUnits="objectBoundingBox"><circle cx=".5" cy=".5" r=".5"/></clipPath>
        <mask id="m" maskContentUnits="objectBoundingBox"><rect width="1" height="1" fill="white" opacity=".5"/></mask>
        <marker id="mk" viewBox="0 0 10 10" refX="5" refY="5" markerWidth="4" markerHeight="4" orient="auto-start-reverse"><path d="M0 0L10 5L0 10z"/></marker>
        <symbol id="s" viewBox="0 0 10 10"><rect width="10" height="10" rx="2" fill="url(#p)"/></symbol>
      </defs>
      <rect x="1" y="1" width="20" height="10" fill="url(#r) red" stroke="url(#g)" stroke-width="2" stroke-dasharray="3 1" clip-path="url(#c)"/>
      <path d="M2 20 q5-10 10 0 t10 0 a5 3 30 1 0 8 4 c1 2 3 4 5 6 s 1 2 3 4 z" fill="none" stroke="black" marker-start="url(#mk)" marker-mid="url(#mk)" marker-end="url(#mk)" pathLength="10"/>
      <use href="#s" x="25" y="2" width="10" height="10" mask="url(#m)" opacity="0.7"/>
      <polyline points="0,0 5,5 10,0 15,5" stroke="blue" stroke-linejoin="round" stroke-linecap="square" vector-effect="non-scaling-stroke"/>
      <polygon points="30 20 35 28 25 28" fill-rule="evenodd" style="transform: rotate(15deg); transform-origin: center; transform-box: fill-box"/>
      <ellipse cx="20" cy="25" rx="5" ry="2" paint-order="stroke markers" stroke="green"/>
      <line x1="0" y1="29" x2="40" y2="29" stroke="currentColor" color="purple"/>
    </svg>"##,
    r##"<svg width="50" height="50">
      <filter id="f" x="-20%" y="-20%" width="140%" height="140%" color-interpolation-filters="linearRGB">
        <feGaussianBlur in="SourceAlpha" stdDeviation="2 1" result="b"/>
        <feOffset dx="2" dy="3" result="o"/>
        <feFlood flood-color="red" flood-opacity=".5"/>
        <feComposite in2="o" operator="arithmetic" k1="1" k2=".5" k3=".5" k4="0"/>
        <feMorphology operator="dilate" radius="1 2"/>
        <feConvolveMatrix order="3" kernelMatrix="1 2 1 2 4 2 1 2 1" edgeMode="wrap" preserveAlpha="true"/>
        <feComponentTransfer><feFuncA type="gamma" amplitude="2" exponent=".5"/><feFuncR type="discrete" tableValues="0 1 0"/></feComponentTransfer>
        <feTurbulence baseFrequency="0.05 0.1" numOctaves="4" stitchTiles="stitch" result="t"/>
        <feDisplacementMap in="SourceGraphic" in2="t" scale="10" xChannelSelector="R" yChannelSelector="B"/>
        <feTile x="5" y="5" width="10" height="10"/>
        <feSpecularLighting surfaceScale="3" specularExponent="20" lighting-color="yellow"><feSpotLight x="10" y="10" z="20" pointsAtX="25" pointsAtY="25" limitingConeAngle="30"/></feSpecularLighting>
        <feDiffuseLighting in="b"><fePointLight x="20" y="20" z="10"/></feDiffuseLighting>
        <feBlend mode="multiply" in2="SourceGraphic"/>
        <feColorMatrix type="hueRotate" values="90"/>
        <feMerge><feMergeNode in="b"/><feMergeNode/></feMerge>
        <feDropShadow dx="1" dy="1" stdDeviation="1" flood-color="blue"/>
      </filter>
      <g filter="url(#f)"><rect x="10" y="10" width="20" height="20" fill="orange"/></g>
      <circle cx="40" cy="40" r="8" style="filter: blur(1px) drop-shadow(2px 2px 1px red) hue-rotate(.5turn) contrast(150%)"/>
      <switch><rect systemLanguage="de" width="5" height="5"/><g requiredExtensions="x"/><rect width="5" height="5" fill="lime"/></switch>
      <a href="https://example.org/"><rect x="44" width="6" height="6"/></a>
    </svg>"##,
    r##"<svg width="60" height="20" font-size="10" style="font-family: sans-serif">
      <style>
        @keyframes spin { from { transform: rotate(0deg) } to { transform: rotate(360deg) } }
        .a { fill: var(--x, teal); animation: spin 1s infinite; }
        @media (min-width: 10px) { text { letter-spacing: 1px } }
      </style>
      <defs><path id="tp" d="M0 18 C20 0 40 0 60 18"/></defs>
      <text x="1 3 5" y="10" dx="1" dy="-1 1" text-anchor="middle" dominant-baseline="middle" class="a">Hi<tspan font-weight="bold" fill="red" dy="2">there</tspan></text>
      <text><textPath href="#tp" startOffset="10%">along a path</textPath></text>
      <image x="40" width="20" height="20" href="data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 2 1'%3E%3Crect width='2' height='1' fill='lime'/%3E%3C/svg%3E"/>
      <rect width="5" height="5"><animate attributeName="x" from="0" to="10" dur="1s"/><set attributeName="fill" to="red"/></rect>
      <svg x="50" y="0" width="10" height="10" viewBox="0 0 1 1" overflow="hidden"><circle cx=".5" cy=".5" r=".7"/></svg>
    </svg>"##,
];

/// Fragments that tend to break parsers and arithmetic.
const NASTY: &[&str] = &[
    "-", "1e39", "-1e39", "NaN", "inf", "0", "-0.0001", "1e-39", "99999999", "%", "url(#", "url(#g)", "url(#f)", "url(#c)", "url(#m)", "#", "(", ")", "\"", "'", "<", ">", "/>", "</g>",
    "<g>", "<use href=\"#s\"/>", "<use href=\"#f\"/>", "e", ".", ",", " ", "\u{0}", "\u{feff}", "é", "😀", "M", "a", "z", "Z", "q", "rotate(", "matrix(0 0 0 0 0 0)", "scale(0)", "skewX(90)",
    "viewBox=\"0 0 0 0\"", "width=\"0\"", "r=\"-1\"", "stdDeviation=\"-5\"", "radius=\"1e9\"", "order=\"0\"", "order=\"1000000\"", "numOctaves=\"1e9\"", "baseFrequency=\"-1\"", "scale=\"1e30\"",
    "x=\"-1e30\"", "width=\"1e30\"", "tableValues=\"\"", "kernelMatrix=\"1\"", "divisor=\"0\"", "targetX=\"-3\"", "limitingConeAngle=\"NaN\"", "specularExponent=\"-9\"", "surfaceScale=\"1e30\"",
    "stroke-dasharray=\"0 0\"", "stroke-dasharray=\"1e-30\"", "stroke-width=\"1e30\"", "stroke-miterlimit=\"0\"", "font-size=\"1e30\"", "letter-spacing=\"-1e30\"", "startOffset=\"-1e9\"",
    "markerWidth=\"1e30\"", "patternTransform=\"scale(1e-30)\"", "gradientTransform=\"scale(0)\"", "offset=\"NaN\"", "x1=\"NaN\"", "fx=\"1e30\"", "fr=\"-1\"", "height=\"-10\"",
];

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

fn boundary(s: &str, mut i: usize) -> usize {
    i = i.min(s.len());
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn mutate(src: &str, rng: &mut Rng) -> String {
    let mut s = src.to_string();
    for _ in 0..1 + rng.below(8) {
        let at = boundary(&s, rng.below(s.len() + 1));
        match rng.below(8) {
            0 => {
                let end = boundary(&s, at + rng.below(40));
                s.replace_range(at..end, "");
            }
            1 | 2 => s.insert_str(at, NASTY[rng.below(NASTY.len())]),
            3 => {
                let end = boundary(&s, at + rng.below(200));
                let piece = s[at..end].to_string();
                let to = boundary(&s, rng.below(s.len() + 1));
                s.insert_str(to, &piece);
            }
            4 => {
                // Replace a number with a nasty one.
                let end = boundary(&s, at + 1 + rng.below(6));
                if s[at..end].chars().all(|c| c.is_ascii_digit() || c == '.') {
                    s.replace_range(at..end, NASTY[rng.below(10)]);
                }
            }
            5 | 6 => {
                // Replace the value of the next attribute.
                if let Some(start) = s[at..].find("=\"").map(|i| at + i + 2) {
                    if let Some(len) = s[start..].find('"') {
                        let value = NASTY[rng.below(NASTY.len())].replace('"', "");
                        s.replace_range(start..start + len, &value);
                    }
                }
            }
            _ => s.truncate(at),
        }
    }
    s
}

#[test]
fn mutated_documents_never_panic() {
    let rounds: usize = std::env::var("SLOP_SVG_FUZZ_ROUNDS").ok().and_then(|v| v.parse().ok()).unwrap_or(150);
    let seed = std::env::var("SLOP_SVG_FUZZ_SEED").ok().and_then(|v| v.parse().ok()).unwrap_or(0x9e37_79b9_7f4a_7c15u64);
    let mut rng = Rng(seed.max(1));
    let mut failures = Vec::new();
    let mut slowest = (std::time::Duration::ZERO, String::new());
    static LAST: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
    panic::set_hook(Box::new(|info| *LAST.lock().unwrap_or_else(|e| e.into_inner()) = info.to_string()));
    for round in 0..rounds {
        for (k, fixture) in FIXTURES.iter().enumerate() {
            let doc = mutate(fixture, &mut rng);
            let size = [(32, 24), (1, 1), (61, 7)][round % 3];
            let start = std::time::Instant::now();
            let result = panic::catch_unwind(|| {
                if let Some(svg) = Svg::parse(&doc) {
                    let _ = svg.natural_size();
                    let img = svg.render(size.0, size.1);
                    assert_eq!(img.rgba.len(), (img.width * img.height * 4) as usize);
                }
            });
            if result.is_err() {
                let message = LAST.lock().unwrap_or_else(|e| e.into_inner()).clone();
                failures.push(format!("round {round}, fixture {k}: {message}\n{doc}"));
            }
            let took = start.elapsed();
            if took > slowest.0 {
                slowest = (took, doc);
            }
        }
    }
    let _ = panic::take_hook();
    assert!(slowest.0 < std::time::Duration::from_secs(10), "took {:?}:\n{}", slowest.0, slowest.1);
    if std::env::var_os("SLOP_SVG_FUZZ_ROUNDS").is_some() {
        eprintln!("slowest {:?}:\n{}", slowest.0, slowest.1);
    }
    if !failures.is_empty() {
        for f in &failures {
            eprintln!("{}", f.lines().next().unwrap_or(""));
        }
    }
    assert!(failures.is_empty(), "{} of {} documents panicked; first:\n{}", failures.len(), rounds * FIXTURES.len(), failures[0]);
}

#[test]
fn unmutated_fixtures_render() {
    for fixture in FIXTURES {
        let svg = Svg::parse(fixture).expect("an svg element");
        let img = svg.render(64, 48);
        assert!(img.rgba.chunks(4).any(|p| p[3] > 0));
    }
}

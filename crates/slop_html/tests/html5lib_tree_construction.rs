//! The html5lib tree construction tests.
//!
//! The `.dat` files in `tests/html5lib/tree-construction/` come from
//! web-platform-tests (`html/syntax/parsing/resources/`), which is where the
//! html5lib-tests project moved them in 2026; their format is described in the
//! README next to them upstream. Each test is some markup and the expected
//! tree in a line-per-node dump format, which [`slop_html::Document::dump`]
//! produces.
//!
//! Every test must pass unless it is on the skip list below. Set
//! `HTML5LIB_VERBOSE=1` to print each failure in full.

use slop_html::{ElementData, FragmentContext, Namespace, ParseOptions};
use std::path::Path;

/// Tests that are out of scope, with the reason. A file name alone skips the
/// whole file; `(file, Some(data))` skips the test with exactly that `#data`.
const SKIP: &[(&str, Option<&str>, &str)] = &[
    // These four files only contain tests whose expected tree depends on
    // running the <script> elements in them (document.write, DOM mutation
    // during parsing). There is no script engine to run them with.
    ("scripted_adoption01.dat", None, "requires executing scripts"),
    ("scripted_ark.dat", None, "requires executing scripts"),
    ("scripted_foster01.dat", None, "requires executing scripts"),
    ("scripted_webkit01.dat", None, "requires executing scripts"),
];

struct Case {
    data: String,
    /// Context element for fragment tests: namespace and local name.
    fragment: Option<(Namespace, String)>,
    /// `Some(true)` for `#script-on`, `Some(false)` for `#script-off`, None
    /// when the test must pass either way.
    scripting: Option<bool>,
    expected: String,
}

fn parse_dat(content: &str) -> Vec<Case> {
    // A test starts at a "#data" (or "#description") line that begins the
    // file or follows an empty line.
    let lines: Vec<&str> = content.split('\n').collect();
    let mut starts = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let after_blank = i == 0 || lines[i - 1].is_empty();
        let described = i > 1 && lines[i - 2] == "#description";
        if after_blank && (*line == "#description" || (*line == "#data" && !described)) {
            starts.push(i);
        }
    }
    let mut cases = Vec::new();
    for (n, &start) in starts.iter().enumerate() {
        let end = starts.get(n + 1).map_or(lines.len(), |&next| next - 1);
        let mut data: Vec<&str> = Vec::new();
        let mut fragment = None;
        let mut scripting = None;
        let mut expected = String::new();
        let mut section = "";
        let mut chunk = lines[start..end].iter().copied();
        while let Some(line) = chunk.next() {
            match (section, line) {
                ("", "#description") => section = "description",
                ("" | "description", "#data") => section = "data",
                ("description", _) => {}
                ("data", "#errors") => section = "errors",
                ("data", _) => data.push(line),
                (_, "#new-errors") => {}
                (_, "#document-fragment") => {
                    let context = chunk.next().expect("context element");
                    fragment = Some(match context.split_once(' ') {
                        Some(("svg", name)) => (Namespace::Svg, name.to_string()),
                        Some(("math", name)) => (Namespace::MathMl, name.to_string()),
                        _ => (Namespace::Html, context.to_string()),
                    });
                }
                (_, "#script-on") => scripting = Some(true),
                (_, "#script-off") => scripting = Some(false),
                (_, "#document") => {
                    expected = chunk.by_ref().collect::<Vec<_>>().join("\n");
                }
                _ => {} // an error line
            }
        }
        assert_eq!(section, "errors", "malformed test at line {}", start + 1);
        cases.push(Case {
            data: data.join("\n"),
            fragment,
            scripting,
            expected: expected.trim_end_matches('\n').to_string(),
        });
    }
    cases
}

fn run(case: &Case, scripting: bool) -> String {
    let options = ParseOptions { scripting, ..Default::default() };
    let doc = match &case.fragment {
        Some((namespace, name)) => {
            let element = ElementData::new(name, *namespace);
            slop_html::parse_fragment_with(&case.data, &FragmentContext::new(&element), &options)
        }
        None => slop_html::parse_with(&case.data, &options),
    };
    doc.dump().trim_end_matches('\n').to_string()
}

#[test]
fn tree_construction() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/html5lib/tree-construction");
    let verbose = std::env::var_os("HTML5LIB_VERBOSE").is_some();
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .expect("vendored tests")
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "dat"))
        .collect();
    files.sort();
    assert!(files.len() >= 60, "the vendored .dat files are missing");

    let (mut total_pass, mut total_fail, mut total_skip) = (0, 0, 0);
    let mut failures = Vec::new();
    for path in &files {
        let file = path.file_name().unwrap().to_str().unwrap();
        let content = std::fs::read_to_string(path).unwrap();
        let cases = parse_dat(&content);
        let (mut pass, mut fail, mut skip) = (0, 0, 0);
        for case in &cases {
            if SKIP.iter().any(|(f, data, _)| *f == file && data.is_none_or(|d| d == case.data)) {
                skip += 1;
                continue;
            }
            let modes: &[bool] = match case.scripting {
                Some(true) => &[true],
                Some(false) => &[false],
                None => &[false, true],
            };
            let mut ok = true;
            for &scripting in modes {
                let actual = run(case, scripting);
                if actual != case.expected {
                    ok = false;
                    failures.push(format!(
                        "{file} (scripting {scripting}, context {:?}): {:?}\n--- expected\n{}\n--- actual\n{}\n",
                        case.fragment, case.data, case.expected, actual
                    ));
                    break;
                }
            }
            if ok {
                pass += 1;
            } else {
                fail += 1;
            }
        }
        println!("{file:45} {pass:4} passed {fail:4} failed {skip:4} skipped");
        assert_eq!(cases.len(), content.matches("\n#document\n").count(), "{file}: test count");
        total_pass += pass;
        total_fail += fail;
        total_skip += skip;
    }
    println!("tree construction: {total_pass} passed, {total_fail} failed, {total_skip} skipped");
    for failure in failures.iter().take(if verbose { usize::MAX } else { 10 }) {
        println!("{failure}");
    }
    assert_eq!(total_fail, 0, "{total_fail} html5lib tree construction tests failed");
    assert!(total_pass > 1700, "suspiciously few tests ran: {total_pass}");
}

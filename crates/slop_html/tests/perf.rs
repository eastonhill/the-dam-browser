//! Parser throughput on a large generated document. Ignored by default:
//!
//! ```sh
//! cargo test -p slop_html --test perf -- --ignored --nocapture
//! ```
//!
//! Prints the time taken by each stage so regressions are easy to spot. The
//! assertions are deliberately loose (a debug build on a slow machine must
//! still pass); the printed numbers are the point.

use std::time::Instant;

/// A document of roughly `target` bytes that mixes what real pages are made
/// of: nested blocks with attributes, long flat lists, tables, misnested
/// formatting (adoption agency), unclosed `<p>`s, entities, comments, inline
/// scripts and styles, and SVG.
fn generate(target: usize) -> String {
    let mut s = String::with_capacity(target + 4096);
    s.push_str("<!DOCTYPE html><html lang=en><head><meta charset=utf-8><title>Big &amp; generated</title>");
    s.push_str("<style>body{margin:0} .a > .b{color:red}</style></head><body>");
    let mut i = 0usize;
    while s.len() < target {
        match i % 8 {
            0 => {
                s.push_str(&format!(
                    "<div class=\"section s{i}\" id=sec{i} data-x='{i}'><h2>Section {i}</h2><p>Lorem ipsum dolor \
                     sit amet, <a href=\"/p?a=1&amp;b={i}\">link {i}</a> consectetur &copy; adipiscing &nbsp;elit.\
                     <p>Second paragraph with <b>bold <i>both</b> italic</i> text.</div>\n"
                ));
            }
            1 => {
                s.push_str("<ul>");
                for j in 0..50 {
                    s.push_str(&format!("<li class=item>Item {j} &lt;{i}&gt;"));
                }
                s.push_str("</ul>\n");
            }
            2 => {
                s.push_str("<table><caption>T</caption><tr><th>a<th>b<th>c");
                for j in 0..20 {
                    s.push_str(&format!("<tr><td>{j}<td>{i}<td><span title=\"x&quot;y\">z</span>"));
                }
                s.push_str("</table>\n");
            }
            3 => {
                s.push_str(&format!("<!-- comment {i} --><script>var x{i} = 1 < 2 && \"</div>\";</script>\n"));
            }
            4 => {
                s.push_str(
                    "<svg viewBox=\"0 0 10 10\"><path d=\"M0 0L10 10\"/><foreignObject><p>html in svg</p>\
                     </foreignObject></svg>\n",
                );
            }
            5 => {
                s.push_str("<p>");
                for _ in 0..40 {
                    s.push_str("plain text words that go on and on ");
                }
                s.push_str("</p>\n");
            }
            6 => {
                s.push_str("<div><div><div><div><div><section><article><p><em>deep</em></p></article></section></div></div></div></div></div>\n");
            }
            _ => {
                s.push_str("<form action=/x><input name=q value=\"&euro;\"><select><option>a<option>b</select><textarea>t &amp; x</textarea></form>\n");
            }
        }
        i += 1;
    }
    s.push_str("</body></html>");
    s
}

#[test]
#[ignore]
fn parse_five_megabytes() {
    let html = generate(5 * 1024 * 1024);
    println!("input: {} bytes", html.len());

    let t = Instant::now();
    let mut tok = slop_html::Tokenizer::new(&html);
    let mut tokens = 0usize;
    while tok.next_token() != slop_html::Token::Eof {
        tokens += 1;
    }
    let tokenize = t.elapsed();
    println!("tokenize only: {tokenize:?} ({tokens} tokens)");

    let t = Instant::now();
    let doc = slop_html::parse(&html);
    let parse = t.elapsed();
    println!("parse: {parse:?} ({} nodes), {:.1} MB/s", doc.nodes.len(), html.len() as f64 / 1e6 / parse.as_secs_f64());

    let t = Instant::now();
    let out = doc.outer_html(slop_html::Document::ROOT);
    println!("serialize: {:?} ({} bytes)", t.elapsed(), out.len());

    let t = Instant::now();
    let text = doc.text_content(slop_html::Document::ROOT);
    println!("text_content: {:?} ({} bytes)", t.elapsed(), text.len());

    let t = Instant::now();
    let reparsed = slop_html::parse(&out);
    println!("reparse of serialization: {:?}", t.elapsed());
    assert_eq!(reparsed.outer_html(slop_html::Document::ROOT), out, "serialization must round-trip");

    assert!(doc.nodes.len() > 100_000);
    // Loose bound: even an unoptimised build should manage 5 MB in this.
    assert!(parse.as_secs() < 60, "parsing took {parse:?}");
}

/// Tag soup that stresses the parts of tree construction that walk lists:
/// active formatting elements (reconstruction, Noah's Ark, adoption
/// agency), the stack of open elements and scope checks, and tables.
#[test]
#[ignore]
fn pathological_inputs() {
    let n = 50_000;
    let cases: Vec<(&str, String)> = vec![
        ("unclosed formatting", "<b><i><u><font color=red>x".repeat(n)),
        ("misnested formatting", "<b><i>x</b>y</i>".repeat(n)),
        ("unclosed <a>", "<a href=#>x".repeat(n)),
        ("deep divs", "<div>".repeat(n)),
        ("unclosed table cells", "<table><tr><td>x".repeat(n / 10)),
        ("stray end tags", "</p></div></span></b>".repeat(n)),
        ("text in table", format!("<table>{}</table>", "text<tr><td>".repeat(n))),
        ("long attribute lists", format!("<div {}></div>", (0..n).map(|i| format!("a{i}=v")).collect::<Vec<_>>().join(" "))),
        ("many entities", "&amp;&lt;&notin;&#x1F600;&#128512;&AMP".repeat(n)),
    ];
    for (name, html) in cases {
        let t = Instant::now();
        let doc = slop_html::parse(&html);
        let elapsed = t.elapsed();
        println!("{name}: {} bytes -> {} nodes in {elapsed:?}", html.len(), doc.nodes.len());
        assert!(elapsed.as_secs() < 30, "{name} took {elapsed:?}");
    }
}

/// A huge flat list exercises sibling bookkeeping (append, text merging,
/// removal) rather than nesting.
#[test]
#[ignore]
fn wide_flat_document() {
    let mut html = String::from("<body><div id=list>");
    for i in 0..200_000 {
        html.push_str(&format!("<span>{i}</span>"));
    }
    let t = Instant::now();
    let mut doc = slop_html::parse(&html);
    println!("parse 200k siblings: {:?}", t.elapsed());
    let list = doc.find_element("div").unwrap();
    let kids = doc.children(list).to_vec();
    let t = Instant::now();
    // Removing from the front is the worst case for a vector of children.
    for &k in kids.iter().take(20_000) {
        doc.remove_child(k);
    }
    println!("remove 20k from the front: {:?}", t.elapsed());
    let t = Instant::now();
    let mut n = 0;
    let mut cur = doc.first_child(list);
    while let Some(c) = cur {
        n += 1;
        cur = doc.next_sibling(c);
    }
    println!("walk {n} siblings: {:?}", t.elapsed());
    assert_eq!(n, 180_000);
}

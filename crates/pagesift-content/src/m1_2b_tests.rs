use std::thread;

use crate::yolowhtml_dom::{Html, NodeRef, ParseScratch, Selector, Tag};
use crate::{DomTagFilter, with_parsed_dom};

fn reference_apply_dom(include: &[Selector], exclude: &[Selector], dom: &Html<'_>) -> String {
    let excluded = |n: NodeRef<'_>| n.is_element() && exclude.iter().any(|s| s.matches(n));
    if include.is_empty() {
        return dom.root().html_without(&excluded);
    }
    let head = dom
        .root()
        .descendants()
        .find(|n| n.tag() == Some(Tag::Head));
    let mut out = String::from("<html><head>");
    if let Some(head) = head {
        for c in head.children() {
            out.push_str(&c.html_without(&excluded));
        }
    }
    out.push_str("</head><body>");
    let included = |n: NodeRef<'_>| include.iter().any(|s| s.matches(n));
    for n in dom.body().descendants() {
        if !n.is_element() || !included(n) || excluded(n) {
            continue;
        }
        if n.ancestors()
            .any(|a| a.is_element() && (included(a) || excluded(a)))
        {
            continue;
        }
        out.push_str(&n.html_without(&excluded));
    }
    out.push_str("</body></html>");
    out
}

#[test]
fn fast_filter_matches_reference_across_edge_cases() {
    let html = concat!(
        "<!DOCTYPE html><html><head>",
        "<title>T &amp; A</title>",
        "<script>var x = 1 < 2 && 3 > 1;</script>",
        "<style>.ad { color: red; }</style>",
        "<meta name=\"d\" content=\"a &quot;b&quot; \u{00a0} ¡\">",
        "</head><body class=\"root\">",
        "<!-- top comment -->",
        "<nav class=\"ad\"><article><p>Hidden in excluded ancestor</p></article></nav>",
        "<article data-k=\"1234567&8901234\u{00a0}5678\">",
        "<p>Plain1234567\u{00a0}890 &lt;tag&gt; ¡hola!</p>",
        "<img src=\"a.png\" alt=\"q&quot;r\"><br><hr><input type=\"text\">",
        "<script>let s = 'a < b & c > d';</script>",
        "<article><p>Nested included</p></article>",
        "<div class=\"ad\">Dropped div</div>",
        "</article>",
        "</body></html>"
    );

    let cases: &[(&[&str], &[&str])] = &[
        (&[], &["script", ".ad"]),
        (&["article", "p"], &[".ad", "script"]),
        (&["body"], &[".ad"]),
        (&["article"], &["body"]),
        (&["script"], &["script"]),
    ];

    let dom = Html::parse(html);
    for (inc_raw, exc_raw) in cases {
        let inc_s: Vec<String> = inc_raw.iter().map(|s| (*s).to_owned()).collect();
        let exc_s: Vec<String> = exc_raw.iter().map(|s| (*s).to_owned()).collect();
        let filter = DomTagFilter::new(&inc_s, &exc_s).unwrap().unwrap();
        let inc_sel: Vec<Selector> = inc_s.iter().map(|s| Selector::parse(s).unwrap()).collect();
        let exc_sel: Vec<Selector> = exc_s.iter().map(|s| Selector::parse(s).unwrap()).collect();
        let got = filter.apply_dom(&dom);
        let expected = reference_apply_dom(&inc_sel, &exc_sel, &dom);
        assert_eq!(
            got, expected,
            "mismatch for include={inc_raw:?} exclude={exc_raw:?}"
        );
    }
}

#[test]
fn swar_escape_handles_nbsp_across_chunk_boundaries_and_empty_inputs() {
    let text_payload = "1234567\u{00a0}8901234\u{00a1}567890&<>\"";
    let html = format!(
        "<html><body><article data-x=\"1234567\u{00a0}8901234\u{00a1}567890&amp;&lt;&gt;&quot;\"><p>{text_payload}</p></article></body></html>"
    );
    let dom = Html::parse(&html);
    let filter = DomTagFilter::new(&["article".into()], &[])
        .unwrap()
        .unwrap();
    let got = filter.apply_dom(&dom);
    assert!(got.contains("data-x=\"1234567&nbsp;8901234\u{00a1}567890&amp;&lt;&gt;&quot;\""));
    assert!(got.contains("<p>1234567&nbsp;8901234\u{00a1}567890&amp;&lt;&gt;\"</p>"));
    assert_eq!(
        got,
        reference_apply_dom(&filter.include, &filter.exclude, &dom)
    );

    let empty_dom = Html::parse("");
    assert_eq!(
        filter.apply_dom(&empty_dom),
        "<html><head></head><body></body></html>"
    );
}

#[test]
fn concurrent_dom_filter_stress() {
    let html = "<html><head><title>X</title><script>1</script></head><body><main><p>Keep &amp; clean</p><aside>Drop</aside></main></body></html>";
    let filter = DomTagFilter::new(&["main".into()], &["aside".into(), "script".into()])
        .unwrap()
        .unwrap();
    let mut handles = Vec::new();
    for _ in 0..8usize {
        let f = filter.clone();
        handles.push(thread::spawn(move || {
            let mut scratch = ParseScratch::default();
            for _ in 0..32usize {
                let out = with_parsed_dom(html, &mut scratch, |dom| f.apply_dom(dom));
                assert!(out.contains("<p>Keep &amp; clean</p>"));
                assert!(!out.contains("Drop"));
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
}

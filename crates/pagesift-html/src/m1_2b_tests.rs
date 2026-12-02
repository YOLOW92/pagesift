use crate::{Html, Tag};

#[test]
fn parses_empty_raw_text_and_deep_trees_safely() {
    let empty = Html::parse("");
    assert_eq!(empty.root().text(), "");

    let raw = Html::parse("<script>if (a < b && c > d) {}</script><p>Hi&nbsp;all</p>");
    let p_text: Vec<String> = raw
        .root()
        .descendants()
        .filter(|n| n.tag() == Some(Tag::P))
        .map(|n| n.text())
        .collect();
    assert_eq!(p_text, ["Hi\u{00a0}all"]);

    let mut deep = String::new();
    for _ in 0..150 {
        deep.push_str("<div>");
    }
    deep.push_str("leaf");
    for _ in 0..150 {
        deep.push_str("</div>");
    }
    let doc = Html::parse(&deep);
    assert!(doc.root().text().contains("leaf"));
}

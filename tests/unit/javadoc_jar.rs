use super::*;

#[test]
fn page_text_keeps_the_main_content_without_tags_scripts_and_navigation() {
    let html = r#"<!DOCTYPE HTML><html><head><title>Foo</title><style>p { }</style></head>
<body class="class-declaration-page">
<header role="banner"><nav><ul><li>Package</li></ul></nav></header>
<main role="main">
<script type="text/javascript">if (a < b) { "</p>"; }</script>
<h1 title="Class Foo">Class Foo</h1>
<div class="block">Keeps <code>List&lt;String&gt;</code>&nbsp;&amp;
   more&#8203;text &#x41; &unknown; a < b.</div>
<pre>  first();
    second();</pre>
<table><tr><td>x</td><td>y</td></tr></table>
</main>
<footer>Copyright</footer></body></html>"#;

    assert_eq!(
        page_text(html),
        "Class Foo\nKeeps List<String> & moretext A &unknown; a < b.\n  first();\n    second();\nx y"
    );
}

#[test]
fn page_text_skips_the_navigation_bars_of_java_8_pages() {
    let html = "<body><!-- ========= START OF TOP NAVBAR ======= -->\
<div class=\"topNav\">Skip navigation links</div>\
<!-- ========= END OF TOP NAVBAR ========= -->\
<div title='a > b'>Documented</div><!-- plain comment --></body>";

    assert_eq!(page_text(html), "Documented");
}

#[test]
fn page_text_of_a_cut_page_ends_at_the_cut() {
    assert_eq!(page_text("<main><p>One</p><p class=\"tw"), "One");
    assert_eq!(page_text("<main>One<script>var two"), "One");
    assert_eq!(page_text("<main>One<!-- two"), "One");
    assert_eq!(page_text(""), "");
}

#[test]
fn class_page_entry_prefers_the_exact_page_over_a_module_directory() {
    let names = [
        "app.module/org/example/Outer.Inner.html",
        "org/example/class-use/Foo.html",
        "src-html/org/example/Foo.html",
        "web.module/org/example/Foo.html",
        "Bare.html",
        "org/example/Outer.Inner.html",
    ]
    .map(str::to_owned);

    assert_eq!(
        class_page_entry(&names, "org.example.Outer$Inner"),
        Some("org/example/Outer.Inner.html")
    );
    assert_eq!(
        class_page_entry(&names, "org.example.Foo"),
        Some("web.module/org/example/Foo.html")
    );
    assert_eq!(class_page_entry(&names, "Bare"), Some("Bare.html"));
    // A default-package class has no page below a directory.
    assert_eq!(class_page_entry(&names, "Foo"), None);
    assert_eq!(class_page_entry(&names, "org.example.Missing"), None);
}

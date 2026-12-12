use rscue_parser::format::{Options, format_source};

fn check(input: &str, expected: &str) {
    let once = format_source(input, Options::default()).unwrap();
    assert_eq!(once, expected);
    assert_eq!(format_source(&once, Options::default()).unwrap(), once);
}

#[test]
fn multiline_list_comma_style_is_stable() {
    check("a:[\n1,\n2\n]\n", "a: [\n\t1,\n\t2,\n]\n");
    check("a:[\n1,\n2\n3,\n]\n", "a: [\n\t1\n\t2\n\t3\n]\n");
    check(
        "a:[\n{x:1},\n{y:2},\n]\n",
        "a: [\n\t{x: 1},\n\t{y: 2},\n]\n",
    );
}

#[test]
fn align_fields_and_preserve_inline_comments_and_interpolations() {
    check(
        "package foo\nimport ( // why\n\"time\"\n)\na : 1\nword: \"a:  \\(a)\" // see a\n",
        "package foo\n\nimport ( // why\n\t\"time\"\n)\n\na:    1\nword: \"a:  \\(a)\" // see a\n",
    );
    check("a: .3E+1\nb: 3.T\n", "a: 0.3e+1\nb: 3.0T\n");
}

#[test]
fn simplify_keeps_hidden_and_definition_strings_quoted() {
    let result = format_source(
        r##""a": 1, "_b": 2, "#c": 3"##,
        Options {
            simplify: true,
            ..Options::default()
        },
    )
    .unwrap();
    assert_eq!(result, "a:    1\n\"_b\": 2\n\"#c\": 3\n");
}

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

#[test]
fn continuations_end_at_the_last_operand() {
    check(
        "x:\n\"a\" |\n\"b\" |\n\"c\"\ny: a |\n{\nv: 2\n} |\nc\nz: true\n",
        "x:\n\t\"a\" |\n\t\t\"b\" |\n\t\t\"c\"\ny: a |\n\t{\n\t\tv: 2\n\t} |\n\tc\nz: true\n",
    );
    check(
        "#T: {\"ONE\", #enumValue:1} |\n{\"TWO\", #enumValue:2}\n",
        "#T: {\"ONE\", #enumValue: 1} |\n\t{\"TWO\", #enumValue: 2}\n",
    );
}

#[test]
fn compact_output_keeps_literal_whitespace_and_inserts_separators() {
    use rscue_parser::format::compact_source;
    let input = r#"// not a value
a: 1 // first
b: {
    x:  [1, 2, 3,]
    y:  "keep  spaces, // and \(a)"
    z?: string
}
c: -2
"#;
    let expected =
        "a: 1, b: {x: [1, 2, 3], y: \"keep  spaces, // and \\(a)\", z?: string}, c: -2\n";
    assert_eq!(compact_source(input).unwrap(), expected);
    assert_eq!(compact_source(expected).unwrap(), expected);
    assert!(compact_source("field: {").is_err());
}

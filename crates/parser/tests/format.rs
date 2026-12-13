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

fn check_simplify(input: &str, expected: &str) {
    let opts = Options {
        simplify: true,
        ..Options::default()
    };
    let once = format_source(input, opts).unwrap();
    assert_eq!(once, expected);
    assert_eq!(format_source(&once, opts).unwrap(), once);
}

#[test]
fn attribute_and_comment_columns() {
    check(
        r##"a:1 @foo() // one
longer:300 @test(a) // two
b:2 // three
child: { inner: 3 @other() }

values:[
1, // one
22, // two
]
"##,
        r##"a:      1   @foo()   // one
longer: 300 @test(a) // two
b:      2            // three
child:  {inner: 3 @other()}

values: [
	1,  // one
	22, // two
]
"##,
    );
}

#[test]
fn bracket_edges_and_documented_chain() {
    check(
        r##"a:{
}
b:[
]
c: {x: {
y:1
}}
l: [
for v in s {
 v
}]
d: p:
 // belongs to q
 q: 1
"##,
        r##"a: {}
b: []
c: {
	x: {
		y: 1
	}
}
l: [
	for v in s {
		v
	}
]
d: p: {
	// belongs to q
	q: 1
}
"##,
    );
}

#[test]
fn interpolation_boundaries() {
    check(
        r##"a: "  \( 2 * x ) and  \( [ a, b ] )   "
b: "keep \(
    1 +
  2) here"
c: #"lit \#(  f( " (  \( 1 + 4 )  ) " , x ) ) end"#
d: """
   before
   \(

   4)
   after
   """
"##,
        r##"a: "  \(2*x) and  \([a, b])   "
b: "keep \(1+2) here"
c: #"lit \#(f(" (  \(1+4)  ) ", x)) end"#
d: """
	before
	\(

		4
	)
	after
	"""
"##,
    );
}

#[test]
fn keyed_comprehensions_and_fallbacks() {
    check(
        r##"@experiment(try)

package p
fallback: true
for key, value in obj { (key):value }
x:[for k,
v in obj { k+v }]
y: [for k,v in obj if k == "x" {v} fallback {0}]
"##,
        r##"@experiment(try)

package p

fallback: true
for key, value in obj {(key): value}
x: [for k, v in obj {k + v}]
y: [for k, v in obj if k == "x" {v} otherwise {0}]
"##,
    );
}

#[test]
fn operators_keep_token_boundaries() {
    check(
        r##"f: f(1 + 2)
r: a | f(x + y)
m: 1 + 2 * 3 * 4
s: b[1+2:3+4]
v: [a[1+2]]
b: f(x + +a, n - -b)
"##,
        r##"f: f(1 + 2)
r: a | f(x+y)
m: 1 + 2*3*4
s: b[1+2 : 3+4]
v: [a[1+2]]
b: f(x + +a, n - -b)
"##,
    );
}

#[test]
fn simplify_doc_markers_and_inline_comments() {
    check_simplify(
        r##"x: {
 a:1 // keep
 [_]: _, t:5
}
y: {
 // open
 [string]: _ // marker
 // field
 f: 1
}
z: {
 b: {c: {d:1}}
}
// keep doc
doc: {prefix: 2}
"##,
        r##"x: {
	a: 1 // keep
	t: 5
	...
}
y: {
	// field
	f: 1
	// open
	... // marker
}
z: b: c: d: 1
// keep doc
doc: {prefix: 2}
"##,
    );
}

#[test]
fn simplify_respects_scope() {
    check_simplify(
        r##"package p
x: 7
obj: {"x":2, got:x}
sel: { "x":3, got: obj.x }
nest: { "x":4, got: {x:5, it:x} }
pattern: ["key"]: string
"package": 9
"import": 8
"##,
        r##"package p

x:    7
obj:  {"x": 2, got: x}
sel:  {x: 3, got: obj.x}
nest: {x: 4, got: {x: 5, it: x}}
pattern: key?: string
"package": 9
"import":  8
"##,
    );
}

#[test]
fn simplify_shadowed_markers() {
    check_simplify(
        r##"a: {let string = "allowed", key: {[string]: _}}
b: {[string]: _, value: 1}
c: {[_]: _, value: 2, ...}
d: { for string in names {key:{[string]:_}}}
"##,
        r##"a: {let string = "allowed", key: [string]: _}
b: {[string]: _, value: 1}
c: {value: 2, ...}
d: {for string in names {key: [string]: _}}
"##,
    );
}

#[test]
fn moving_an_open_marker_cannot_comment_out_a_closing_brace() {
    check_simplify(
        "x: {[_]: _, // open\nv: 1}",
        "x: {\n\tv: 1\n\t... // open\n}\n",
    );
    check_simplify(
        "x: {[_]: _, // open\nv: 1,\n}",
        "x: {\n\tv: 1\n\t... // open\n}\n",
    );
}

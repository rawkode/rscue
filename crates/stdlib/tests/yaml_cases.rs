//! YAML scalar and merge behavior verified against CUE v0.18.0.
use rscue_core::{MaterializedValue, ValueView};
use rscue_stdlib::yaml::{unmarshal_yaml, unmarshal_yaml_stream};

fn decode(s: &str) -> MaterializedValue {
    unmarshal_yaml(s.as_bytes()).unwrap_or_else(|err| panic!("{s:?}: {err}"))
}

#[test]
fn quoted_or_string_tagged_keys_are_not_merge_keys() {
    for s in [
        r#""<<": "literal""#,
        "'<<': literal",
        r#"{"<<": "literal"}"#,
        "{'<<': literal}",
        "!!str <<: literal",
        "label: example\n\"<<\": literal",
        "!!merge <<: {\"<<\": literal}",
    ] {
        let v = decode(s);
        assert_eq!(
            v.lookup_field("<<").unwrap().as_str(),
            Some("literal"),
            "{s}"
        );
    }
}

#[test]
fn aliases_across_indentation_and_explicit_overrides() {
    for s in [
        "defaults: &d\n  host: db\n  port: 80\nservice:\n  <<: *d\n  port: 8080\n",
        "defaults: &d {host: db, port: 80}\nservice: {<<: *d, port: 8080}\n",
        "defaults: &d # application defaults\n  \"host\": db\n  port: 80\nservice:\n  <<: [*d, {host: wrong}]\n  port: 8080\n",
    ] {
        let v = decode(s);
        let service = v.lookup_field("service").unwrap();
        assert_eq!(
            service.lookup_field("host").unwrap().as_str(),
            Some("db"),
            "{s}"
        );
        assert_eq!(
            service
                .lookup_field("port")
                .unwrap()
                .as_int()
                .unwrap()
                .to_string(),
            "8080",
            "{s}"
        );
        let original = v.lookup_field("defaults").unwrap();
        assert_eq!(
            original
                .lookup_field("port")
                .unwrap()
                .as_int()
                .unwrap()
                .to_string(),
            "80",
            "{s}"
        );
    }
    let m = decode("a: 1\n<<: [{a: 2}, {a: 3, b: 4}]\n");
    assert_eq!(
        m.lookup_field("a").unwrap().as_int().unwrap().to_string(),
        "2"
    );
    assert_eq!(
        m.lookup_field("b").unwrap().as_int().unwrap().to_string(),
        "4"
    );
    assert!(unmarshal_yaml(b"a: 1\na: 2\n").is_err());
    assert!(unmarshal_yaml(b"<<: error\n").is_err());
    assert!(unmarshal_yaml_stream(b"---\na: &d {a: 1}\n---\nb: *d\n").is_err());
}

#[test]
fn explicit_yaml_tags_use_the_original_spelling() {
    for (source, expected) in [
        ("!!str 0123", "0123"),
        ("!!str True", "True"),
        ("!!str null", "null"),
        ("!!str ~", "~"),
        ("!!str .nan", ".nan"),
        ("!<tag:yaml.org,2002:str> 010", "010"),
        ("!!str", ""),
        ("!!timestamp 2024-04-03", "2024-04-03"),
    ] {
        assert_eq!(decode(source).as_str(), Some(expected), "{source}");
    }
    assert_eq!(decode("!!bool 0").as_bool(), Some(false));
    assert_eq!(decode("!!float \"4\"").as_int().unwrap().to_string(), "4");
    assert_eq!(decode("!!binary YWJj").as_bytes(), Some(&b"abc"[..]));
    assert_eq!(decode("!!binary").as_bytes(), Some(&b""[..]));
    assert!(
        unmarshal_yaml(b"!local value")
            .unwrap_err()
            .message
            .contains("cannot unmarshal tag")
    );
}

#[test]
fn tagged_scalars_and_flow_values_keep_their_own_colons() {
    for input in [
        "!!str \"a: b\"",
        "!!str 'a: b'",
        "!<tag:yaml.org,2002:str> \"a: b\"",
    ] {
        assert_eq!(decode(input).as_str(), Some("a: b"), "{input}");
    }
    let m = decode("v: !!str {a: 1}");
    assert_eq!(
        m.lookup_field("v")
            .unwrap()
            .lookup_field("a")
            .unwrap()
            .as_int()
            .unwrap()
            .to_string(),
        "1"
    );
    let m = decode("!<tag:yaml.org,2002:str> <<: literal");
    assert_eq!(m.lookup_field("<<").unwrap().as_str(), Some("literal"));
}

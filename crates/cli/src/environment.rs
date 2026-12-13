//! Validate CUE's process flags before running a command. These are separate
//! from the versioned file-level @experiment directives read by the parser.
use std::collections::BTreeMap;
use std::num::IntErrorKind;

use rscue_core::rawarg;
use rscue_loader::module::go_quote;

use crate::args::pflag_bool;

pub(crate) struct Flags {
    pub(crate) format_v2: bool,
    pub(crate) tools_flow: bool,
}

pub(crate) fn read() -> Result<Flags, String> {
    let experiments = std::env::var_os("CUE_EXPERIMENT").unwrap_or_default();
    let debug = std::env::var_os("CUE_DEBUG").unwrap_or_default();
    parse(&rawarg::decode(&experiments), &rawarg::decode(&debug))
}

fn parse(experiments: &str, debug: &str) -> Result<Flags, String> {
    let format_v2 =
        parse_experiments(experiments).map_err(|e| format!("error in CUE_EXPERIMENT: {e}"))?;
    let tools_flow = parse_debug(debug).map_err(|e| format!("error in CUE_DEBUG: {e}"))?;
    Ok(Flags {
        format_v2,
        tools_flow,
    })
}

fn quoted(s: &str) -> String {
    go_quote(s, '"')
}

fn parse_experiments(s: &str) -> Result<bool, String> {
    if s.is_empty() {
        return Ok(true);
    }
    // Repeating a flag replaces its value. Invalid booleans fail during
    // parsing, even when a later occurrence would override the value.
    let mut flags = BTreeMap::new();
    for item in s.split(',').filter(|s| !s.is_empty()) {
        let (name, value) = item.split_once('=').unwrap_or((item, ""));
        let enabled = value.is_empty()
            || pflag_bool(value).map_err(|_| {
                format!(
                    "invalid value {} for experiment {}",
                    quoted(value),
                    quoted(name)
                )
            })?;
        flags.insert(name, enabled);
    }
    let format_v2 = flags.remove("formatv2").unwrap_or(true);
    flags.remove("openapiv2");
    flags.remove("yamlgoccy");
    let mut errors = Vec::new();
    // Stable experiments are checked in CUE's declaration order. Unknown
    // names follow, sorted lexically for reproducible diagnostics.
    for name in [
        "modules",
        "yamlv3decoder",
        "decodeint64",
        "embed",
        "toposort",
        "evalv3",
        "keepvalidators",
        "cmdreferencepkg",
    ] {
        if flags.remove(name) == Some(false) {
            errors.push(format!("cannot disable stable experiment {}", quoted(name)));
        }
    }
    for name in flags.keys() {
        errors.push(format!("unknown experiment {}", quoted(name)));
    }
    if errors.is_empty() {
        Ok(format_v2)
    } else {
        Err(errors.join("\n"))
    }
}

fn parse_debug(s: &str) -> Result<bool, String> {
    let mut tools_flow = false;
    let mut errors = Vec::new();
    for item in s.split(',').filter(|s| !s.is_empty()) {
        let (name, value) = item
            .split_once('=')
            .map_or((item, None), |(k, v)| (k, Some(v)));
        match name {
            "logeval" => {
                let Some(value) = value else {
                    errors.push("value needed for int flag \"logeval\"".to_owned());
                    continue;
                };
                if let Err(e) = value.parse::<isize>() {
                    let reason = match e.kind() {
                        IntErrorKind::PosOverflow | IntErrorKind::NegOverflow => {
                            "value out of range"
                        }
                        _ => "invalid syntax",
                    };
                    errors.push(format!(
                        "invalid int value for logeval: strconv.Atoi: parsing {}: {reason}",
                        quoted(value)
                    ));
                }
            }
            "http" | "strict" | "sharing" | "sortfields" | "opendef" | "toolsflow"
            | "parsertrace" => {
                let value = value.unwrap_or("true");
                match pflag_bool(value) {
                    Ok(enabled) if name == "toolsflow" => tools_flow = enabled,
                    Ok(_) => {}
                    Err(_) => errors.push(format!("invalid bool value for {name}: strconv.ParseBool: parsing {}: invalid syntax", quoted(value))),
                }
            }
            _ => errors.push(format!("unknown flag {}", quoted(item))),
        }
    }
    if errors.is_empty() {
        Ok(tools_flow)
    } else {
        Err(errors.join("\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_flags_are_case_sensitive_with_last_value_winning() {
        let flags = parse(
            "formatv2=0,,formatv2=T,evalv3=f,evalv3=",
            "toolsflow,toolsflow=False,logeval=-1",
        )
        .unwrap();
        assert!(flags.format_v2);
        assert!(!flags.tools_flow);
        let flags = parse("formatv2=F,openapiv2=1,yamlgoccy=0", "toolsflow").unwrap();
        assert!(!flags.format_v2);
        assert!(flags.tools_flow);
        assert_eq!(
            parse_experiments("bad=maybe,bad").unwrap_err(),
            "invalid value \"maybe\" for experiment \"bad\""
        );
        assert_eq!(
            parse_experiments("z,evalv3=0,modules=f,A").unwrap_err(),
            concat!(
                "cannot disable stable experiment \"modules\"\n",
                "cannot disable stable experiment \"evalv3\"\n",
                "unknown experiment \"A\"\nunknown experiment \"z\"",
            )
        );
    }

    #[test]
    fn debug_errors_retain_input_order_and_types() {
        assert_eq!(
            parse_debug("logeval,unknown=1,http=,logeval=xyz").unwrap_err(),
            concat!(
                "value needed for int flag \"logeval\"\n",
                "unknown flag \"unknown=1\"\n",
                "invalid bool value for http: strconv.ParseBool: parsing \"\": invalid syntax\n",
                "invalid int value for logeval: strconv.Atoi: parsing \"xyz\": invalid syntax",
            )
        );
        assert!(
            parse_debug("logeval=9999999999999999999999999")
                .unwrap_err()
                .ends_with("value out of range")
        );
    }
}

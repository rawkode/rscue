//! Registration of CUE universe and all standard library packages.

pub mod crypto;
pub mod encoding_base64;
pub mod encoding_csv;
pub mod encoding_hex;
pub mod encoding_json;
pub mod encoding_openapi;
pub mod encoding_toml;
pub mod encoding_yaml;
pub mod html;
pub mod list;
pub mod math;
pub mod math_bits;
pub mod net;
pub mod path;
pub mod regexp;
pub mod strconv;
pub mod strings;
pub mod struct_pkg;
pub mod text_tabwriter;
pub mod text_template;
pub mod time;
pub mod tool;
pub mod universe;
pub mod uuid_pkg;

use std::sync::{Arc, LazyLock};

use rustc_hash::FxHashMap;

use crate::traits::{DefaultStdlibRegistry, StdlibPackage, StdlibRegistry};

macro_rules! register_lazy {
    ($registry:expr, $path:expr, $builder:path) => {
        $registry.register_lazy_package($path, || Arc::new($builder()) as Arc<dyn StdlibPackage>);
    };
}

/// Register the universe and all native standard library packages.
pub fn register_all_packages(registry: &mut DefaultStdlibRegistry) {
    register_lazy!(registry, "", universe::build_package);
    register_lazy!(registry, "strings", strings::build_package);
    register_lazy!(registry, "list", list::build_package);
    register_lazy!(registry, "struct", struct_pkg::build_package);
    register_lazy!(registry, "encoding/json", encoding_json::build_package);
    register_lazy!(
        registry,
        "encoding/openapi",
        encoding_openapi::build_package
    );
    register_lazy!(registry, "encoding/toml", encoding_toml::build_package);
    register_lazy!(registry, "encoding/yaml", encoding_yaml::build_package);
    register_lazy!(registry, "regexp", regexp::build_package);
    register_lazy!(registry, "strconv", strconv::build_package);
    register_lazy!(registry, "math", math::build_package);
    register_lazy!(registry, "math/bits", math_bits::build_package);
    register_lazy!(registry, "path", path::build_package);
    register_lazy!(registry, "net", net::build_package);
    register_lazy!(registry, "time", time::build_package);
    register_lazy!(registry, "encoding/base64", encoding_base64::build_package);
    register_lazy!(registry, "encoding/hex", encoding_hex::build_package);
    register_lazy!(registry, "encoding/csv", encoding_csv::build_package);
    register_lazy!(registry, "crypto/ed25519", crypto::build_ed25519_package);
    register_lazy!(registry, "crypto/hmac", crypto::build_hmac_package);
    register_lazy!(registry, "crypto/sha1", crypto::build_sha1_package);
    register_lazy!(registry, "crypto/sha256", crypto::build_sha256_package);
    register_lazy!(registry, "crypto/sha512", crypto::build_sha512_package);
    register_lazy!(registry, "crypto/md5", crypto::build_md5_package);
    register_lazy!(registry, "uuid", uuid_pkg::build_package);
    register_lazy!(registry, "html", html::build_package);
    register_lazy!(registry, "text/tabwriter", text_tabwriter::build_package);
    register_lazy!(registry, "text/template", text_template::build_package);
}

/// Resolve the final path component of a builtin package when it uniquely
/// identifies a package in the default registry, including CUE tool schemas.
pub fn package_by_name(name: &str) -> Option<&'static str> {
    static BY_NAME: LazyLock<FxHashMap<&'static str, Option<&'static str>>> = LazyLock::new(|| {
        let mut paths = FxHashMap::default();
        for path in DefaultStdlibRegistry::shared()
            .package_paths()
            .into_iter()
            .chain(tool::PACKAGES.iter().map(|&(path, _)| path))
            .filter(|p| !p.is_empty())
        {
            let name = path.rsplit('/').next().unwrap();
            paths
                .entry(name)
                .and_modify(|p| *p = None)
                .or_insert(Some(path));
        }
        paths
    });

    BY_NAME.get(name).copied().flatten()
}

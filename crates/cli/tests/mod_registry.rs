//! Real HTTP round trips through the CLI server, including interoperability with Go CUE.
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};

use rscue_loader::{CueCacheLayout, remove_cache_dir};

const RSCUE: &str = env!("CARGO_BIN_EXE_rscue");

struct Registry(Child);
impl Drop for Registry {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn run(program: &Path, root: &Path, args: &[&str], registry: &str, cache: &Path) -> Output {
    let config = tempfile::tempdir().unwrap();
    Command::new(program)
        .args(args)
        .current_dir(root)
        .env("CUE_REGISTRY", registry)
        .env("CUE_CACHE_DIR", cache)
        .env("CUE_CONFIG_DIR", config.path().join("config"))
        .env("DOCKER_CONFIG", config.path().join("docker"))
        .env_remove("DOCKER_AUTH_CONFIG")
        .output()
        .unwrap()
}

fn round_trip(publisher: &Path, reader: &Path) {
    let mut server = Registry(
        Command::new(RSCUE)
            .args(["mod", "registry"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut lines = BufReader::new(server.0.stdout.take().unwrap()).lines();
    let listen = lines.next().unwrap().unwrap();
    let address = listen.strip_prefix("listening on ").unwrap();
    assert!(
        address
            .parse::<std::net::SocketAddr>()
            .unwrap()
            .ip()
            .is_loopback()
    );
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source");
    let client = dir.path().join("client");
    for root in [&source, &client] {
        fs::create_dir_all(root.join("cue.mod")).unwrap();
    }
    fs::write(
        source.join("cue.mod/module.cue"),
        r#"module: "mod.example/blah@v0"
language: version: "v0.9.0"
source: kind: "self"
"#,
    )
    .unwrap();
    let data = source.join("data.cue");
    fs::write(&data, "package blah\nblah: 42\n").unwrap();
    fs::write(
        client.join("cue.mod/module.cue"),
        r#"module: "other.example/test@v0"
language: version: "v0.9.0"
deps: "mod.example/blah@v0": v: "v0.0.1"
"#,
    )
    .unwrap();
    fs::write(
        client.join("test.cue"),
        "package test\nimport \"mod.example/blah\"\nanswer: blah.blah\n",
    )
    .unwrap();

    let publish = || {
        let cache = tempfile::tempdir().unwrap();
        run(
            publisher,
            &source,
            &["mod", "publish", "v0.0.1"],
            address,
            cache.path(),
        )
    };
    let output = publish();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        format!("published mod.example/blah@v0.0.1 to {address}/mod.example/blah:v0.0.1\n")
    );
    assert_eq!(
        lines.next().unwrap().unwrap(),
        "tagged mod.example/blah@v0.0.1"
    );
    assert!(
        publish().status.success(),
        "identical content should be accepted"
    );
    fs::write(&data, "package blah\nblah: 23\n").unwrap();
    let conflict = publish();
    assert!(!conflict.status.success(), "tags must be immutable");
    let export = ["export", ".", "-e", "answer"];
    let online = dir.path().join("online");
    let output = run(reader, &client, &export, address, &online);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"42\n");

    // An export with a pinned dependency may only download its .zip.
    // Rebuild the other CLI's extraction with that archive alone.
    drop(server);
    let offline = dir.path().join("offline");
    let downloads = CueCacheLayout::from_cue_cache_dir(&online);
    let replay = CueCacheLayout::from_cue_cache_dir(&offline);
    let archive = |cache: &CueCacheLayout| {
        cache
            .download_file("mod.example/blah", "v0.0.1", "zip")
            .unwrap()
    };
    let target = archive(&replay);
    fs::create_dir_all(target.parent().unwrap()).unwrap();
    fs::copy(archive(&downloads), target).unwrap();
    let output = run(publisher, &client, &export, "none", &offline);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"42\n");
    let extracted = replay.extract_dir("mod.example/blah", "v0.0.1").unwrap();
    assert!(extracted.join("data.cue").is_file());
    remove_cache_dir(&online).unwrap();
    remove_cache_dir(&offline).unwrap();
}

#[test]
fn local_registry_preserves_published_module() {
    round_trip(Path::new(RSCUE), Path::new(RSCUE));
}

#[test]
#[ignore = "requires the pinned Go CUE executable"]
fn go_cue_can_publish_and_consume() {
    let go = std::env::var_os("GO_CUE_BIN").unwrap();
    round_trip(Path::new(&go), Path::new(RSCUE));
    round_trip(Path::new(RSCUE), Path::new(&go));
}

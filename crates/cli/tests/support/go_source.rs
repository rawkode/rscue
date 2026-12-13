//! Optional Go integration for unmodified upstream "get go" scripts. All
//! dependency files come from each archive's .gomodproxy directory.
use super::Script;
use std::fs::File;
use std::io::Write;
use std::path::Path;
use zip::{ZipWriter, write::SimpleFileOptions};

pub(super) fn configure(
    script: &mut Script,
    files: &[(String, String)],
    bin: &Path,
) -> Result<(), String> {
    let proxy = script.root.path().join("proxy");
    std::fs::create_dir(&proxy).map_err(|e| e.to_string())?;
    build_proxy(&proxy, files).map_err(|e| e.to_string())?;
    script
        .env
        .insert("RSCUE_GO_BIN".into(), bin.display().to_string());
    script
        .env
        .insert("GOPROXY".into(), format!("file://{}", proxy.display()));
    script.env.insert("GOSUMDB".into(), "off".into());
    script.env.insert("GOTOOLCHAIN".into(), "local".into());
    script.env.insert("GOENV".into(), "off".into());
    script.env.insert("GOFLAGS".into(), "-modcacherw".into());
    script.env.insert(
        "GOPATH".into(),
        script.root.path().join("gopath").display().to_string(),
    );
    if let Ok(cache) = std::env::var("GOCACHE") {
        script.env.insert("GOCACHE".into(), cache);
    }
    Ok(())
}

fn build_proxy(root: &Path, files: &[(String, String)]) -> Result<(), Box<dyn std::error::Error>> {
    let mut archives = std::collections::BTreeMap::new();
    for (path, data) in files {
        let Some((dir, name)) = path
            .strip_prefix(".gomodproxy/")
            .and_then(|rest| rest.split_once('/'))
        else {
            continue;
        };
        let (module, version) = dir.rsplit_once('_').ok_or("missing Go module version")?;
        let module = module.replace('_', "/");
        let directory = root.join(&module).join("@v");
        std::fs::create_dir_all(&directory)?;
        if matches!(name, ".info" | ".mod") {
            std::fs::write(directory.join(format!("{version}{name}")), data)?;
            std::fs::write(directory.join("list"), format!("{version}\n"))?;
        } else {
            let zip = directory.join(format!("{version}.zip"));
            if !archives.contains_key(&zip) {
                archives.insert(zip.clone(), ZipWriter::new(File::create(&zip)?));
            }
            let writer = archives.get_mut(&zip).unwrap();
            writer.start_file(
                format!("{module}@{version}/{name}"),
                SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored),
            )?;
            writer.write_all(data.as_bytes())?;
        }
    }
    for (_, writer) in archives {
        writer.finish()?;
    }
    Ok(())
}

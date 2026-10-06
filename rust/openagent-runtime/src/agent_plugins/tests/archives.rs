use super::*;

#[test]
fn selects_only_verified_github_archives() {
    let release = GitHubLatestRelease {
        body: None,
        tag_name: "v2.0.0".to_string(),
        html_url: "https://github.com/example/plugin/releases/tag/v2.0.0".to_string(),
        assets: vec![GitHubReleaseAsset {
            name: "plugin.zip".to_string(),
            browser_download_url:
                "https://github.com/example/plugin/releases/download/v2/plugin.zip".to_string(),
            digest: Some(format!("sha256:{}", "a".repeat(64))),
        }],
    };
    let asset = select_plugin_asset(&release).unwrap();
    assert_eq!(asset.name, "plugin.zip");
    assert!(select_plugin_asset(&GitHubLatestRelease {
        assets: vec![GitHubReleaseAsset {
            digest: None,
            ..release.assets[0].clone()
        }],
        ..release
    })
    .is_none());
}

#[test]
fn rejects_archive_path_traversal() {
    for path in [
        "../outside",
        "/outside",
        "C:/outside",
        "C:outside",
        r"C:\outside",
        r"..\outside",
        r"\\server\share\outside",
        "nested/file:stream",
    ] {
        assert!(archive_relative_path(Path::new(path)).is_err(), "{path}");
    }
    assert_eq!(
        archive_relative_path(Path::new("nested/plugin.json")).unwrap(),
        PathBuf::from("nested/plugin.json")
    );
}

#[test]
fn recognizes_archive_urls_and_legacy_package_roots() {
    assert_eq!(
        marketplace_archive_name("https://example.com/plugin.tar.gz"),
        Some("plugin.tar.gz".to_string())
    );
    assert!(marketplace_archive_name("https://example.com/plugin").is_none());
    let temp = tempfile::tempdir().unwrap();
    write(&temp.path().join(".codex-plugin/plugin.json"), "{}");
    assert_eq!(find_extracted_package(temp.path()).unwrap(), temp.path());
}

#[test]
fn rejects_archive_traversal_entries() {
    let mut buffer = Cursor::new(Vec::new());
    {
        let mut writer = zip::ZipWriter::new(&mut buffer);
        let options: zip::write::SimpleFileOptions = Default::default();
        writer.start_file("plugin.json", options).unwrap();
        std::io::Write::write_all(&mut writer, b"{}").unwrap();
        writer.start_file("../escaped.txt", options).unwrap();
        std::io::Write::write_all(&mut writer, b"escape").unwrap();
        writer.finish().unwrap();
    }
    let temp = tempfile::tempdir().unwrap();
    let destination = temp.path().join("extracted");
    let error = extract_plugin_archive(&buffer.into_inner(), "plugin.zip", &destination)
        .expect_err("traversal entry must be rejected");
    assert!(error.contains("escapes package root"), "{error}");
    assert!(!temp.path().join("escaped.txt").exists());
}

#[test]
fn extracts_git_archive_tarballs_with_a_global_pax_header() {
    // A package built from a repository checkout opens with
    // `pax_global_header`, so rejecting that metadata member would reject
    // every such release.
    let mut builder = tar::Builder::new(Vec::new());
    append_tar_entry(
        &mut builder,
        tar::EntryType::XGlobalHeader,
        "pax_global_header",
        PAX_GLOBAL_HEADER,
    );
    append_tar_entry(
        &mut builder,
        tar::EntryType::Regular,
        "plugin.json",
        &b"{}"[..],
    );
    let archive = gzip(&builder.into_inner().unwrap());

    let temp = tempfile::tempdir().unwrap();
    let destination = temp.path().join("extracted");
    extract_plugin_archive(&archive, "plugin-1.2.3.tar.gz", &destination)
        .expect("a git archive tarball must extract");
    assert_eq!(
        std::fs::read_to_string(destination.join("plugin.json")).unwrap(),
        "{}"
    );
    assert!(!destination.join("pax_global_header").exists());
}

#[test]
fn rejects_tar_entries_that_are_neither_files_nor_directories() {
    // Skipping the pax metadata member must not open the archive to
    // device, FIFO, or sparse members.
    let mut builder = tar::Builder::new(Vec::new());
    append_tar_entry(&mut builder, tar::EntryType::Fifo, "pipe", &b""[..]);
    let archive = gzip(&builder.into_inner().unwrap());

    let temp = tempfile::tempdir().unwrap();
    let error = extract_plugin_archive(&archive, "plugin.tar.gz", &temp.path().join("out"))
        .expect_err("a FIFO member must be rejected");
    assert!(error.contains("only files and directories"), "{error}");
}

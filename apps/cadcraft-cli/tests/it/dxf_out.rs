//! `convert --binary` and `--gzip` write a smaller DXF that `info` (and the editor) read back as
//! the same drawing; without them the DXF is ASCII as before.

use std::process::{Command, Output};

fn cli(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_cadcraft-cli")).args(args).output().unwrap()
}

fn info(path: &std::path::Path) -> serde_json::Value {
    let out = cli(&["info", path.to_str().unwrap()]);
    assert!(out.status.success(), "{:?}: {}", out.status, String::from_utf8_lossy(&out.stderr));
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn binary_and_gzip_dxf_output_read_back_as_the_same_drawing() {
    let dir = std::env::temp_dir().join(format!("cc-cli-dxf-out-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let sample = dir.join("sample.dxf");
    assert!(cli(&["sample", "floorplan", sample.to_str().unwrap()]).status.success());
    let input = sample.to_str().unwrap();

    let write = |name: &str, flags: &[&str]| {
        let out_path = dir.join(name);
        let mut args = vec!["convert", input, out_path.to_str().unwrap()];
        args.extend_from_slice(flags);
        let out = cli(&args);
        assert!(out.status.success(), "{flags:?}: {}", String::from_utf8_lossy(&out.stderr));
        let bytes = std::fs::read(&out_path).unwrap();
        // The `wrote` line gives the size of the file written.
        assert!(String::from_utf8_lossy(&out.stderr).contains(&format!("({} bytes)", bytes.len())), "{flags:?}");
        (out_path, bytes)
    };
    let (ascii_path, ascii) = write("ascii.dxf", &[]);
    let (binary_path, binary) = write("binary.dxf", &["--binary"]);
    let (gzip_path, gzip) = write("gzip.dxf", &["--gzip"]);
    let (both_path, both) = write("both.dxf", &["--binary", "--gzip"]);

    assert!(std::str::from_utf8(&ascii).is_ok_and(|t| t.contains("SECTION")), "ASCII by default");
    assert!(binary.starts_with(b"AutoCAD Binary DXF\r\n\x1a\0") && binary.len() < ascii.len());
    assert!(gzip.starts_with(&[0x1f, 0x8b]) && gzip.len() * 2 < ascii.len(), "{} of {}", gzip.len(), ascii.len());
    assert!(both.starts_with(&[0x1f, 0x8b]));
    // Each compressed file holds what the flag beside it asks for.
    let unpack = |b: &[u8]| {
        let mut out = Vec::new();
        std::io::Read::read_to_end(&mut flate2::read::GzDecoder::new(b), &mut out).unwrap();
        out
    };
    assert!(std::str::from_utf8(&unpack(&gzip)).is_ok_and(|t| t.contains("SECTION")), "--gzip holds an ASCII DXF");
    assert!(unpack(&both).starts_with(b"AutoCAD Binary DXF\r\n\x1a\0"), "--binary --gzip holds a binary DXF");

    let want = info(&ascii_path);
    for p in [&binary_path, &gzip_path, &both_path] {
        let got = info(p);
        assert_eq!(got["entityCount"], want["entityCount"], "{}", p.display());
        assert_eq!(got["counts"], want["counts"], "{}", p.display());
        assert_eq!(got["layers"], want["layers"], "{}", p.display());
    }
    let _ = std::fs::remove_dir_all(&dir);
}

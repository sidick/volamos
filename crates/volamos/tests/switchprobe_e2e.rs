//! `extras/switchprobe` runs to the end with `--ppc` (issue #742). This guards the probe, which
//! checks itself that both CPUs' code runs; the times are for real machines.

use std::process::{Command, Output};

fn probe(flags: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_volamos"))
        .args(["--no-config", "--cpu", "68040"])
        .args(flags)
        .arg(format!(
            "{}/../../extras/switchprobe/switchprobe",
            env!("CARGO_MANIFEST_DIR")
        ))
        .arg("QUICK")
        .output()
        .expect("failed to run volamos")
}

#[test]
fn every_measurement_works_with_either_library() {
    for flag in ["--ppc", "--ppc=warpos"] {
        let output = probe(&[flag]);
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{flag}: {output:?}");
        assert!(output.stderr.is_empty(), "{flag}: {output:?}");
        assert!(stdout.starts_with("switchprobe 1 quick\n"), "{stdout}");
        assert!(stdout.ends_with("# done\n"), "{flag}: {stdout}");
        assert!(!stdout.contains("failed"), "{flag}: {stdout}");
        let rows = stdout
            .lines()
            .skip_while(|line| !line.starts_with("# test"));
        // 2 plain ones, 2 for each of 4 sizes, 3 for each of 6; and the two comments.
        assert_eq!(rows.count(), 2 + 2 * 4 + 3 * 6 + 2, "{flag}: {stdout}");
    }
}

#[test]
fn it_says_so_without_a_powerpc_library() {
    let output = probe(&[]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(20), "{output:?}");
    assert_eq!(stdout, "switchprobe: no powerpc.library\n");
}

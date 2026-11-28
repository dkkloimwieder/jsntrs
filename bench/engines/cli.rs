use std::process::{Command, Output};

fn run(args: &[&str]) -> Output {
    Command::new(env!(concat!("CARGO_BIN_EXE_", env!("CARGO_PKG_NAME"))))
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn evaluates_inline_data_files_and_defaults() {
    let cases: &[(&[&str], &str)] = &[
        (&["-expr", "$sum($)", "-data", "[1,2]", "-n", "2"], "3\n"),
        (
            &[
                "-expr",
                "Account.Order[0].OrderID",
                "-datafile",
                "../../../testdata/datasets/dataset5.json",
            ],
            "\"order103\"\n",
        ),
        (&["-expr", "$"], "{}\n"),
        (&["-expr", "missing"], ""),
        (&["-expr", "1", "-n", "0"], ""),
    ];
    for &(args, expected) in cases {
        let output = run(args);
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.stdout, expected.as_bytes(), "{args:?}");
    }
}

#[test]
fn reports_input_errors() {
    let cases: &[(&[&str], &str)] = &[
        (&[], "usage:"),
        (&["-expr"], "missing value for -expr"),
        (&["-data"], "missing value for -data"),
        (&["-datafile"], "missing value for -datafile"),
        (&["-n"], "missing value for -n"),
        (&["-expr", "1", "-n", "many"], "invalid -n"),
        (
            &["-expr", "1", "-datafile", "missing-fixture.json"],
            "cannot read",
        ),
        (&["-expr", "("], "parse failed"),
        (&["-expr", "$error(\"bad input\")"], "eval failed"),
    ];
    for &(args, message) in cases {
        let output = run(args);
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(message),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

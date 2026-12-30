use super::expand;
use std::fs;
use std::path::PathBuf;

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("visiontest-args-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn write(&self, name: &str, data: impl AsRef<[u8]>) -> String {
        let path = self.0.join(name);
        fs::write(&path, data).unwrap();
        format!("@{}", path.display())
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn args(words: &[&str]) -> Vec<String> {
    words.iter().map(|word| (*word).to_owned()).collect()
}

#[test]
fn expands_nested_files_in_order_and_allows_repeated_includes() {
    let dir = Fixture::new();
    let option = dir.write("option", "--json");
    let outer = dir.write("command", format!("get_device_info {option} -p android"));
    assert_eq!(
        expand(args(&["--standalone", &outer, &option])).unwrap(),
        [
            "--standalone",
            "get_device_info",
            "--json",
            "-p",
            "android",
            "--json"
        ]
    );
}

#[test]
fn follows_clikt_quoting_escaping_and_comments() {
    let dir = Fixture::new();
    let file = dir.write(
        "args",
        "input_text '文字 #text' \"\" a\\ b c\\#d#end\r\n --target-text=\"x y\" 'it\\'s' a\\\n  b",
    );
    assert_eq!(
        expand(vec![file]).unwrap(),
        [
            "input_text",
            "文字 #text",
            "",
            "a b",
            "c#d",
            "--target-text=x y",
            "it's",
            "ab"
        ]
    );
}

#[test]
fn leaves_option_values_and_terminated_arguments_literal_across_boundaries() {
    let dir = Fixture::new();
    let command = dir.write("args", "input_text -p ios @@user --target-text");
    assert_eq!(
        expand(args(&[
            "--trace-performance",
            "@trace",
            &command,
            "@missing",
            "--",
            "@@name",
            "@file"
        ]))
        .unwrap(),
        [
            "--trace-performance",
            "@trace",
            "input_text",
            "-p",
            "ios",
            "@user",
            "--target-text",
            "@missing",
            "--",
            "@@name",
            "@file"
        ]
    );
    assert_eq!(
        expand(args(&["flow", "--step", "@@text", "--json", "@@literal"])).unwrap(),
        ["flow", "--step", "@@text", "--json", "@literal"]
    );
}

#[test]
fn matches_clikt_format_errors_including_zero_based_line_numbers() {
    let dir = Fixture::new();
    for (body, line, reason) in [
        ("text\\", 0, "file ends with \\"),
        ("# comment\n'unclosed", 1, "unclosed quote"),
    ] {
        let file = dir.write("bad", body);
        let path = &file[1..];
        assert_eq!(
            expand(args(&[&file])).unwrap_err(),
            (
                2,
                format!("incorrect format in file {path} line {line}: {reason}\n")
            )
        );
    }
}

#[test]
fn distinguishes_root_and_subcommand_read_failures() {
    let dir = Fixture::new();
    let file = format!("@{}/missing", dir.0.display());
    let message = format!("{} not found\n", &file[1..]);
    assert_eq!(expand(args(&[&file])).unwrap_err(), (1, message.clone()));
    assert_eq!(expand(args(&["init", &file])).unwrap_err(), (2, message));
}

#[test]
fn rejects_lifecycle_commands_from_files() {
    let dir = Fixture::new();
    let file = dir.write("command", "daemon stop");
    assert_eq!(expand(vec![file]).unwrap_err().0, 2);
    assert_eq!(
        expand(args(&["daemon", "@stop"])).unwrap(),
        ["daemon", "@stop"]
    );
}

#[test]
fn rejects_cycles_non_regular_files_and_invalid_utf8() {
    let dir = Fixture::new();
    let cycle = dir.write("cycle", format!("@{}/cycle", dir.0.display()));
    let binary = dir.write("binary", [0xff]);
    for file in [
        cycle,
        binary,
        format!("@{}", dir.0.display()),
        "@/dev/null".to_owned(),
    ] {
        assert!(expand(args(&[&file])).is_err(), "{file}");
    }
}

#[test]
fn bounds_tokens_and_aggregate_bytes_even_across_repeated_includes() {
    let dir = Fixture::new();
    let tokens = dir.write("tokens", "a ".repeat(65_537));
    let bytes = dir.write("bytes", " ".repeat(4 * 1024 * 1024 + 1));
    assert_eq!(expand(vec![tokens]).unwrap_err().0, 2);
    assert_eq!(expand(args(&[&bytes, &bytes])).unwrap_err().0, 2);
}

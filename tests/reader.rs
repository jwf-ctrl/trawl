use std::path::Path;
use std::process::{Command, Stdio};
use trawl::{document, ipc};

#[test]
fn documents_are_read_by_a_helper() {
    let folder = std::env::temp_dir().join(format!("trawl-documents-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    let text = folder.join("letter.rtf");
    std::fs::write(&text, r"{\rtf1\ansi Dear \b neighbour\b0,\par the bridge is \'fcber the river.}").unwrap();
    let damaged = folder.join("damaged.rtf");
    std::fs::write(&damaged, [0u8; 64]).unwrap();
    let mut helper = Command::new(env!("CARGO_BIN_EXE_trawl"))
        .arg(document::READER)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let (mut input, mut output) = (helper.stdin.take().unwrap(), helper.stdout.take().unwrap());
    let mut read = |path: &Path| {
        ipc::send(&mut input, &[&[0], path.to_str().unwrap().as_bytes()].concat()).unwrap();
        ipc::receive(&mut output, ipc::MAX_REPLY).unwrap()
    };
    assert!(document::is_one("C:\\letter.RTF") && !document::is_one("C:\\letter.txt"));
    let _ = read(&damaged);
    let answer = read(&text);
    let words: Vec<&str> = std::str::from_utf8(&answer[1..]).unwrap().split_whitespace().collect();
    assert_eq!((answer[0], words.join(" ").as_str()), (1, "Dear neighbour, the bridge is über the river."));
    drop(input);
    assert!(helper.wait().unwrap().success());
    std::fs::remove_dir_all(&folder).unwrap();
}

use serde::Serialize;
use serde::de::DeserializeOwned;
use std::io;
use std::path::Path;

pub fn load<T: DeserializeOwned>(file: &Path) -> io::Result<Option<T>> {
    let about = |kind: io::ErrorKind, error: &dyn std::fmt::Display| io::Error::new(kind, format!("{}: {error}", file.display()));
    let text = match std::fs::read_to_string(file) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(about(error.kind(), &error)),
    };
    let without_byte_order_mark = text.trim_start_matches('\u{feff}');
    serde_json::from_str(without_byte_order_mark).map(Some).map_err(|error| about(io::ErrorKind::InvalidData, &error))
}

pub fn save(file: &Path, value: &impl Serialize) -> io::Result<()> {
    let fresh = file.with_extension("new");
    std::fs::write(&fresh, serde_json::to_string_pretty(value)? + "\n")?;
    std::fs::rename(&fresh, file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::os::windows::fs::OpenOptionsExt;

    #[test]
    fn missing_damaged_and_locked_files_are_told_apart() {
        let folder = std::env::temp_dir().join(format!("trawl-saved-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let file = folder.join("some.json");
        assert!(load::<Value>(&file).unwrap().is_none());

        save(&file, &json!({ "a": 1 })).unwrap();
        assert_eq!(load::<Value>(&file).unwrap(), Some(json!({ "a": 1 })));
        assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 1);

        std::fs::write(&file, "\u{feff}{\"a\": 2}").unwrap();
        assert_eq!(load::<Value>(&file).unwrap(), Some(json!({ "a": 2 })));

        std::fs::write(&file, "{\"a\": ").unwrap();
        assert_eq!(load::<Value>(&file).unwrap_err().kind(), io::ErrorKind::InvalidData);

        let lock = std::fs::OpenOptions::new().read(true).share_mode(0).open(&file).unwrap();
        let locked = load::<Value>(&file).unwrap_err();
        assert!(![io::ErrorKind::InvalidData, io::ErrorKind::NotFound].contains(&locked.kind()), "{locked}");
        drop(lock);
        std::fs::remove_dir_all(&folder).unwrap();
    }
}

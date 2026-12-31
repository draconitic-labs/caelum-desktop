//! Saved icon cells, written into `[desktop.icons.positions]` of the config
//! file the shell was started with. The file is edited in place: every
//! other table, value and comment stays as it was.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;

/// Replaces the positions table in the file at `path` with `positions`
/// (`[column, row]` by file name), atomically (temporary file, rename).
pub fn save_positions(path: &Path, positions: &BTreeMap<String, [u32; 2]>) -> io::Result<()> {
    let text = std::fs::read_to_string(path)?;
    let mut doc: toml_edit::DocumentMut = text.parse().map_err(io::Error::other)?;
    let desktop = doc
        .entry("desktop")
        .or_insert_with(implicit_table)
        .as_table_mut()
        .ok_or_else(|| io::Error::other("[desktop] is not a table"))?;
    let icons = desktop
        .entry("icons")
        .or_insert_with(toml_edit::table)
        .as_table_mut()
        .ok_or_else(|| io::Error::other("[desktop.icons] is not a table"))?;
    let mut table = toml_edit::Table::new();
    for (name, [c, r]) in positions {
        let mut cell = toml_edit::Array::new();
        cell.push(i64::from(*c));
        cell.push(i64::from(*r));
        table.insert(name, toml_edit::value(cell));
    }
    icons.insert("positions", toml_edit::Item::Table(table));
    caelum_config::Config::write_text(path, &doc.to_string()).map_err(io::Error::other)
}

fn implicit_table() -> toml_edit::Item {
    let mut t = toml_edit::Table::new();
    t.set_implicit(true);
    toml_edit::Item::Table(t)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edits_only_the_positions() {
        let d = crate::wallpaper::mailbox::tests::scratch("save");
        let path = d.join("caelum.toml");
        let before = "# my settings\n[theme]\naccent = \"#926ee4\" # purple\n\n[desktop.icons]\nenabled = true\n\n[desktop.icons.positions]\n\"old.desktop\" = [1, 2]\n";
        std::fs::write(&path, before).unwrap();
        let p = BTreeMap::from([
            ("a b.desktop".to_owned(), [3, 0]),
            ("z.md".to_owned(), [0, 9]),
        ]);
        save_positions(&path, &p).unwrap();
        let after = std::fs::read_to_string(&path).unwrap();
        assert!(
            after.starts_with("# my settings\n[theme]\naccent = \"#926ee4\" # purple\n"),
            "{after}"
        );
        assert!(after.contains("enabled = true"));
        assert!(!after.contains("old.desktop"));
        let config: caelum_config::Config = toml::from_str(&after).unwrap();
        assert_eq!(config.desktop.icons.positions, p);
        // A file without the tables gets them.
        std::fs::write(&path, "[theme]\n").unwrap();
        save_positions(&path, &p).unwrap();
        let config: caelum_config::Config =
            toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(config.desktop.icons.positions, p);
        // One with a mistake in it stays as it is: the icons on screen
        // are the import's, not the user's.
        let broken = "[input]\nkeyboard = 5\n[desktop.icons.positions]\n\"mine\" = [1, 2]\n";
        std::fs::write(&path, broken).unwrap();
        assert!(save_positions(&path, &p).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), broken);
        std::fs::remove_dir_all(d).unwrap();
    }
}

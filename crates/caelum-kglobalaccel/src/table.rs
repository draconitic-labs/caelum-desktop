//! Caelum's shortcut table in `caelum.toml`, edited in place (R2's lens:
//! the first entry an owner has gets the keys, its later ones go, a new
//! one is appended only when there was none), keeping every other line,
//! comment and entry order of the file as it is.

use std::io;
use std::path::Path;

use caelum_config::{Config, Shortcut};
use toml_edit::{ArrayOfTables, DocumentMut, Item, Table, Value};

use crate::registry::{Owner, Registry};

/// Caelum's shortcuts as the file has them now (none if there is no file).
pub fn load(path: &Path) -> Result<Vec<Shortcut>, String> {
    match Config::load_from(path) {
        Ok(c) => Ok(c.shortcuts),
        Err(caelum_config::Error::Io(_, e)) if e.kind() == io::ErrorKind::NotFound => {
            Ok(Vec::new())
        }
        Err(e) => Err(e.to_string()),
    }
}

fn entry(table: &str) -> Option<Shortcut> {
    toml::from_str(table).ok()
}

fn keys_value(keys: &[String]) -> Value {
    let mut a = toml_edit::Array::new();
    for k in keys {
        a.push(k.as_str());
    }
    Value::Array(a)
}

fn new_table(s: &Shortcut) -> Option<Table> {
    let text = toml::to_string(s).ok()?;
    let doc: DocumentMut = text.parse().ok()?;
    Some(doc.as_table().clone())
}

/// The file's name for the list (`[[shortcut]]`).
const KEY: &str = "shortcut";

/// Gives `owner` these keys in the document's `[[shortcut]]` entries.
pub fn set_keys(
    doc: &mut DocumentMut,
    reg: &Registry,
    owner: &Owner,
    keys: &[String],
) -> Result<(), String> {
    if doc.get(KEY).is_none() {
        doc[KEY] = Item::ArrayOfTables(ArrayOfTables::new());
    }
    let item = doc.get_mut(KEY).ok_or("no shortcuts")?;
    let new = Shortcut {
        keys: keys.to_vec(),
        action: owner.action.clone(),
        kde: owner.kde.clone(),
    };
    if let Some(tables) = item.as_array_of_tables_mut() {
        let owned: Vec<usize> = tables
            .iter()
            .enumerate()
            .filter(|(_, t)| entry(&t.to_string()).is_some_and(|e| reg.owns(owner, &e)))
            .map(|(i, _)| i)
            .collect();
        match owned.split_first() {
            Some((&first, rest)) => {
                for &i in rest.iter().rev() {
                    tables.remove(i);
                }
                if let Some(t) = tables.get_mut(first) {
                    t["keys"] = Item::Value(keys_value(keys));
                }
            }
            None if !keys.is_empty() => {
                tables.push(new_table(&new).ok_or("cannot write the entry")?)
            }
            None => {}
        }
        return Ok(());
    }
    // `shortcut = [{ … }, …]`.
    let array = item
        .as_array_mut()
        .ok_or("`shortcut` is neither a list nor tables")?;
    let owned: Vec<usize> = array
        .iter()
        .enumerate()
        .filter(|(_, v)| {
            v.as_inline_table()
                .and_then(|t| entry(&t.clone().into_table().to_string()))
                .is_some_and(|e| reg.owns(owner, &e))
        })
        .map(|(i, _)| i)
        .collect();
    match owned.split_first() {
        Some((&first, rest)) => {
            for &i in rest.iter().rev() {
                array.remove(i);
            }
            if let Some(t) = array.get_mut(first).and_then(Value::as_inline_table_mut) {
                t.insert("keys", keys_value(keys));
            }
        }
        None if !keys.is_empty() => array.push(
            new_table(&new)
                .ok_or("cannot write the entry")?
                .into_inline_table(),
        ),
        None => {}
    }
    Ok(())
}

/// Edits the file at `path` and writes it through a rename.
pub fn save_keys(
    path: &Path,
    reg: &Registry,
    owner: &Owner,
    keys: &[String],
) -> Result<(), String> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let mut doc: DocumentMut = text
        .parse()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    set_keys(&mut doc, reg, owner, keys)?;
    Config::write_text(path, &doc.to_string()).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use caelum_config::Action;
    use caelum_config::plasma::Sources;

    fn reg() -> Registry {
        let d = std::env::temp_dir().join(format!("caelum-kga-table-{}", std::process::id()));
        Registry::new(Sources {
            home: d.clone(),
            config_home: d.join("c"),
            data_home: d.join("d"),
        })
    }

    const FILE: &str = "# my shortcuts\n[[shortcut]]\nkeys = [\"Alt+F4\"]\naction = \"close_window\"\nkde = \"kwin/Window Close\"\n\n\
                        [[shortcut]]\nkeys = [\"Super+Return\"] # terminal\naction = \"spawn\"\ncommand = [\"foot\"]\n\n\
                        [[shortcut]]\nkeys = [\"Ctrl+q\"]\naction = \"close_window\"\nkde = \"kwin/Window Close\"\n";

    fn shortcuts(doc: &DocumentMut) -> Vec<Shortcut> {
        Config::from_toml(&doc.to_string()).unwrap().shortcuts
    }

    #[test]
    fn edits_in_place() {
        let r = reg();
        let close = Owner {
            action: Action::CloseWindow,
            kde: Some("kwin/Window Close".into()),
        };
        let mut doc: DocumentMut = FILE.parse().unwrap();
        set_keys(&mut doc, &r, &close, &["Super+q".into()]).unwrap();
        let text = doc.to_string();
        assert!(
            text.starts_with("# my shortcuts\n[[shortcut]]\nkeys = [\"Super+q\"]\n"),
            "{text}"
        );
        assert!(text.contains("# terminal"));
        let s = shortcuts(&doc);
        assert_eq!(s.len(), 2, "the later entry is gone");
        assert_eq!(
            s[1].action,
            Action::Spawn {
                command: vec!["foot".into()]
            }
        );
        // Empty keys leave the entry, so a re-import does not bring it back.
        set_keys(&mut doc, &r, &close, &[]).unwrap();
        assert_eq!(shortcuts(&doc)[0].keys, Vec::<String>::new());
        // A new owner is appended.
        let lock = Owner {
            action: Action::Lock,
            kde: Some("ksmserver/Lock Session".into()),
        };
        set_keys(&mut doc, &r, &lock, &["Super+l".into()]).unwrap();
        let s = shortcuts(&doc);
        assert_eq!(
            (s[2].keys.clone(), s[2].kde.clone()),
            (vec!["Super+l".to_owned()], lock.kde.clone())
        );
        // Entries no Plasma shortcut owns, as the `caelum` component.
        let spawn = Owner {
            action: Action::Spawn {
                command: vec!["foot".into()],
            },
            kde: None,
        };
        set_keys(&mut doc, &r, &spawn, &["Super+t".into()]).unwrap();
        assert_eq!(shortcuts(&doc)[1].keys, ["Super+t"]);
    }

    #[test]
    fn inline_list_and_no_list() {
        let r = reg();
        let close = Owner {
            action: Action::CloseWindow,
            kde: Some("kwin/Window Close".into()),
        };
        let mut doc: DocumentMut = "shortcut = [{ keys = [\"Alt+F4\"], action = \"close_window\", kde = \"kwin/Window Close\" }]\n".parse().unwrap();
        set_keys(&mut doc, &r, &close, &["Super+q".into(), "Alt+F4".into()]).unwrap();
        assert_eq!(shortcuts(&doc)[0].keys, ["Super+q", "Alt+F4"]);
        let mut doc: DocumentMut = "[session]\n".parse().unwrap();
        set_keys(&mut doc, &r, &close, &["Super+q".into()]).unwrap();
        assert_eq!(shortcuts(&doc)[0].kde.as_deref(), Some("kwin/Window Close"));
        assert!(doc.to_string().starts_with("[session]\n"));
    }
}

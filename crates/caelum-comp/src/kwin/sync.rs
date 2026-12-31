//! Plasma's settings files into `caelum.toml`: the leaves a change touched,
//! and only those.
//!
//! `a` is the import of Plasma's files as they were (kept on disk as the
//! snapshot), `b` the import now. Every leaf where they differ is written
//! into `caelum.toml` with `b`'s value; every other leaf keeps what the
//! file holds, hand edits included. Tables are walked to their leaves;
//! arrays (rules, desktops, activities) are single leaves.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use toml::Value;
use toml_edit::{DocumentMut, Item, TableLike};

/// Top-level keys owned by other code, never written here: the global
/// shortcuts (`caelum-kglobalaccel`), the shell's panels, and the outputs
/// (Caelum writes those itself when they change).
/// The keys are the serialized ones (`caelum.toml`'s `[[shortcut]]`,
/// `[[panel]]`, `[[output]]`).
pub const EXCLUDED: &[&str] = &["shortcut", "panel", "output"];

/// The files the importer reads (`caelum_config::plasma::import`), in
/// `~/.config` and its `kdedefaults` copy. A change to any other file is
/// ignored.
pub const WATCHED: &[&str] = &[
    "kdeglobals",
    "kcminputrc",
    "kxkbrc",
    "kwinrc",
    "kwinrulesrc",
    "kscreenlockerrc",
    "powerdevilrc",
    "plasmaparc",
    "kactivitymanagerdrc",
    "kactivitymanagerd-statsrc",
    "kglobalshortcutsrc",
    "plasmashellrc",
    "plasma-org.kde.plasma.desktop-appletsrc",
    "kwinoutputconfig.json",
    "klaunchrc", "kaccessrc",
];

pub type Path_ = Vec<String>;

/// A config as a TOML value (what `caelum.toml` holds).
pub fn to_value(config: &caelum_config::Config) -> Value {
    Value::try_from(config).unwrap_or(Value::Table(Default::default()))
}

/// The leaves of `v`: tables flattened, everything else a leaf.
pub fn leaves(v: &Value) -> BTreeMap<Path_, Value> {
    fn walk(v: &Value, path: &mut Path_, out: &mut BTreeMap<Path_, Value>) {
        match v {
            Value::Table(t) => {
                for (k, x) in t {
                    path.push(k.clone());
                    walk(x, path, out);
                    path.pop();
                }
            }
            other => {
                out.insert(path.clone(), other.clone());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(v, &mut Vec::new(), &mut out);
    out
}

/// One leaf to write: `Some` sets it, `None` removes it (gone from `b`).
#[derive(Clone, Debug, PartialEq)]
pub struct Change {
    pub path: Path_,
    pub value: Option<Value>,
}

/// The leaves where `a` and `b` differ, outside [`EXCLUDED`], removals
/// first (a leaf that became a table is removed before its new leaves go in).
pub fn changes(a: &Value, b: &Value) -> Vec<Change> {
    let (la, lb) = (leaves(a), leaves(b));
    let keys: BTreeSet<&Path_> = la.keys().chain(lb.keys()).collect();
    let mut out: Vec<Change> = keys
        .into_iter()
        .filter(|k| !k.first().is_some_and(|t| EXCLUDED.contains(&t.as_str())))
        .filter(|k| la.get(*k) != lb.get(*k))
        .map(|k| Change {
            path: k.clone(),
            value: lb.get(k).cloned(),
        })
        .collect();
    out.sort_by_key(|c| c.value.is_some());
    out
}

/// `v` as a `toml_edit` item (an array of tables stays one).
fn item(v: &Value) -> Result<Item, String> {
    let mut t = toml::Table::new();
    t.insert("v".into(), v.clone());
    let text = toml::to_string(&t).map_err(|e| e.to_string())?;
    let mut doc: DocumentMut = text.parse().map_err(|e| format!("{e}"))?;
    doc.remove("v").ok_or_else(|| "lost value".to_owned())
}

fn set(t: &mut dyn TableLike, path: &[String], it: Item) {
    let Some((key, rest)) = path.split_first() else {
        return;
    };
    if rest.is_empty() {
        // A key already there keeps its place, the comment above it and
        // the one after its value (`insert` would reformat the key).
        match (t.get_mut(key), it) {
            (Some(Item::Value(old)), Item::Value(mut new)) => {
                *new.decor_mut() = old.decor().clone();
                *old = new;
            }
            (Some(slot), it) => *slot = it,
            (None, it) => {
                t.insert(key, it);
            }
        }
        return;
    }
    if !t.get(key).is_some_and(Item::is_table_like) {
        let mut nt = toml_edit::Table::new();
        nt.set_implicit(true);
        t.insert(key, Item::Table(nt));
    }
    if let Some(child) = t.get_mut(key).and_then(Item::as_table_like_mut) {
        set(child, rest, it);
    }
}

fn remove(t: &mut dyn TableLike, path: &[String]) {
    match path {
        [] => {}
        [key] => {
            t.remove(key);
        }
        [key, rest @ ..] => {
            if let Some(child) = t.get_mut(key).and_then(Item::as_table_like_mut) {
                remove(child, rest);
            }
        }
    }
}

/// Writes `changes` into `doc`.
pub fn apply(doc: &mut DocumentMut, changes: &[Change]) -> Result<(), String> {
    for c in changes {
        match &c.value {
            Some(v) => set(doc.as_table_mut(), &c.path, item(v)?),
            None => remove(doc.as_table_mut(), &c.path),
        }
    }
    Ok(())
}

/// Applies `changes` to the config file at `path`, keeping its comments and
/// order; returns whether the file changed. The result must still load as a
/// config, or nothing is written.
pub fn apply_file(path: &Path, changes: &[Change]) -> Result<bool, String> {
    if changes.is_empty() {
        return Ok(false);
    }
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut doc: DocumentMut = text
        .parse()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    apply(&mut doc, changes)?;
    let out = doc.to_string();
    if out == text {
        return Ok(false);
    }
    caelum_config::Config::from_toml(&out)
        .map_err(|e| format!("the merged config does not load: {e}"))?;
    write_atomic(path, &out)?;
    Ok(true)
}

/// Writes `text` to `path` through a temporary file renamed over it.
pub fn write_atomic(path: &Path, text: &str) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let tmp = path.with_extension("tmp-caelum-kwin");
    std::fs::write(&tmp, text).map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))
}

/// Writes `outputs` into the `[[output]]` entries of the config file at
/// `path`, matched by name (the Display page's changes,
/// `protocols/kde_output.rs`): only the keys whose value differs are
/// written, so comments and the other keys stay; an output the file does
/// not list is appended. Returns whether the file changed.
pub fn save_outputs(path: &Path, outputs: &[caelum_config::OutputConfig]) -> Result<bool, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let out = outputs_merged(&text, outputs)?;
    if out == text {
        return Ok(false);
    }
    write_atomic(path, &out)?;
    Ok(true)
}

fn outputs_merged(text: &str, outputs: &[caelum_config::OutputConfig]) -> Result<String, String> {
    let file = caelum_config::Config::from_toml(text).map_err(|e| e.to_string())?;
    let mut doc: DocumentMut = text.parse().map_err(|e| format!("{e}"))?;
    let table = |o: &caelum_config::OutputConfig| match Value::try_from(o) {
        Ok(Value::Table(t)) => Ok(t),
        Ok(_) => Err("an output is not a table".to_owned()),
        Err(e) => Err(e.to_string()),
    };
    if !doc.contains_key("output") {
        doc.insert("output", Item::ArrayOfTables(Default::default()));
    }
    let list = doc
        .get_mut("output")
        .and_then(Item::as_array_of_tables_mut)
        .ok_or("`output` is not a list of [[output]] tables")?;
    for o in outputs {
        let want = table(o)?;
        let i = list
            .iter()
            .position(|t| t.get("name").and_then(Item::as_str) == Some(o.name.as_str()));
        // What the file means now: its entry, or the defaults.
        let has = match i {
            Some(_) => file.outputs.iter().find(|f| f.name == o.name).cloned(),
            None => None,
        };
        let has = table(&has.unwrap_or_default())?;
        let i = i.unwrap_or_else(|| {
            list.push(toml_edit::Table::new());
            list.len() - 1
        });
        let t = list.get_mut(i).expect("present");
        let keys: BTreeSet<&String> = want.keys().chain(has.keys()).collect();
        for k in keys {
            match want.get(k) {
                Some(v) if has.get(k) != Some(v) => {
                    set(t, std::slice::from_ref(k), item(v)?);
                }
                Some(_) => {}
                None => {
                    t.remove(k);
                }
            }
        }
    }
    let out = doc.to_string();
    caelum_config::Config::from_toml(&out)
        .map_err(|e| format!("the saved config does not load: {e}"))?;
    Ok(out)
}

/// The snapshot of the last import, or `None` when there is none yet.
pub fn load_snapshot(path: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(path).ok()?;
    text.parse::<toml::Table>().ok().map(Value::Table)
}

pub fn save_snapshot(path: &Path, v: &Value) -> Result<(), String> {
    let text = toml::to_string(v).map_err(|e| e.to_string())?;
    write_atomic(path, &text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(text: &str) -> Value {
        Value::Table(text.parse::<toml::Table>().unwrap())
    }

    #[test]
    fn only_changed_leaves() {
        let a = v(
            "[theme]\nfont = \"Noto Sans\"\nfont_size = 10.0\n[input.keyboard]\nlayout = \"us\"\n",
        );
        let b =
            v("[theme]\nfont = \"Inter\"\nfont_size = 10.0\n[input.keyboard]\nlayout = \"us\"\n");
        assert_eq!(
            changes(&a, &b),
            vec![Change {
                path: vec!["theme".into(), "font".into()],
                value: Some(Value::String("Inter".into()))
            }]
        );
        assert!(changes(&a, &a).is_empty());
    }

    #[test]
    fn excluded_and_arrays() {
        let a = v("shortcut = [1]\n[windows]\ndesktops = [\"A\"]\n");
        let b = v("shortcut = [2]\n[windows]\ndesktops = [\"A\", \"B\"]\n");
        let c = changes(&a, &b);
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].path, vec!["windows".to_owned(), "desktops".to_owned()]);
        // The real keys: a config differing only in its panels, outputs
        // and shortcuts gives no changes.
        let x = caelum_config::Config::default();
        let mut y = x.clone();
        y.panels.push(Default::default());
        y.outputs.push(Default::default());
        y.shortcuts.push(caelum_config::Shortcut {
            keys: vec!["Super+x".into()],
            action: caelum_config::Action::CloseWindow,
            kde: None,
        });
        assert!(changes(&to_value(&x), &to_value(&y)).is_empty());
    }

    #[test]
    fn merge_keeps_hand_edits_and_comments() {
        let file = "# my config\n[theme]\n# my font\nfont = \"Noto Sans\" # chosen in Plasma\nicon_theme = \"Mine\" # by hand\n\n[windows]\ndesktop_rows = 1\n";
        let a = v(
            "[theme]\nfont = \"Noto Sans\"\nicon_theme = \"breeze\"\n[windows]\ndesktop_rows = 1\n",
        );
        let b =
            v("[theme]\nfont = \"Inter\"\nicon_theme = \"breeze\"\n[windows]\ndesktop_rows = 2\n");
        let mut doc: DocumentMut = file.parse().unwrap();
        apply(&mut doc, &changes(&a, &b)).unwrap();
        let out = doc.to_string();
        assert!(out.starts_with("# my config\n"), "{out}");
        assert!(out.contains("icon_theme = \"Mine\" # by hand"), "{out}");
        assert!(
            out.contains("# my font\nfont = \"Inter\" # chosen in Plasma\n"),
            "{out}"
        );
        let t: toml::Table = out.parse().unwrap();
        assert_eq!(t["theme"]["font"].as_str(), Some("Inter"));
        assert_eq!(t["windows"]["desktop_rows"].as_integer(), Some(2));
    }

    #[test]
    fn new_tables_removed_leaves_and_inline_tables() {
        let a = v("[input.pointer]\naccel_speed = 0.0\n[idle]\nlock_after_s = 300\n");
        let b = v("[input.pointer]\naccel_speed = 0.5\n[screen_edges]\ndelay_ms = 150\n");
        let mut doc: DocumentMut =
            "input = { pointer = { accel_speed = 0.0 } }\n[idle]\nlock_after_s = 300\n"
                .parse()
                .unwrap();
        apply(&mut doc, &changes(&a, &b)).unwrap();
        let t: toml::Table = doc.to_string().parse().unwrap();
        assert_eq!(t["input"]["pointer"]["accel_speed"].as_float(), Some(0.5));
        assert_eq!(t["screen_edges"]["delay_ms"].as_integer(), Some(150));
        assert!(t["idle"].get("lock_after_s").is_none());
    }

    #[test]
    fn arrays_of_tables() {
        let a = v("[windows]\nrows = 1\n");
        let b = v("[windows]\nrows = 1\n[[windows.rule]]\nkind = \"keep_above\"\napp_id = \"x\"\n");
        let mut doc: DocumentMut = "[windows]\nrows = 1\n".parse().unwrap();
        apply(&mut doc, &changes(&a, &b)).unwrap();
        let t: toml::Table = doc.to_string().parse().unwrap();
        assert_eq!(t["windows"]["rule"][0]["app_id"].as_str(), Some("x"));
    }

    #[test]
    fn outputs_saved_in_place() {
        let file = "# mine\n[[output]]\n# the desk\nname = \"DP-1\"\nmode = \"2560x1440@144\"\n\n[theme]\nfont = \"Inter\"\n";
        let mut dp = caelum_config::Config::from_toml(file).unwrap().outputs[0].clone();
        dp.scale = 1.25;
        dp.position = Some([0, 0]);
        let hdmi = caelum_config::OutputConfig {
            name: "HDMI-A-1".into(),
            position: Some([2048, 0]),
            ..Default::default()
        };
        let out = outputs_merged(file, &[dp.clone(), hdmi.clone()]).unwrap();
        assert!(out.starts_with("# mine\n[[output]]\n# the desk\nname = \"DP-1\"\nmode = \"2560x1440@144\"\n"), "{out}");
        let back = caelum_config::Config::from_toml(&out).unwrap();
        assert_eq!(back.outputs, vec![dp.clone(), hdmi.clone()]);
        assert_eq!(back.theme.font, "Inter");
        // Defaults are not written out.
        assert!(!out.contains("enabled"), "{out}");
        // Saving the same again changes nothing.
        assert_eq!(outputs_merged(&out, &[dp, hdmi]).unwrap(), out);
    }

    #[test]
    fn decoration_sizes_an_old_import_wrote_are_removed() {
        // Imports before Breeze's sizes were worked out from the font wrote
        // 29 and 6; the import now leaves them unset, so the next start
        // takes them out of the file and the compositor works them out.
        let now = to_value(&caelum_config::Config::default());
        let mut before = now.clone();
        let deco = before["windows"]["decorations"].as_table_mut().unwrap();
        deco.insert("titlebar_height".into(), Value::Integer(29));
        deco.insert("resize_border".into(), Value::Integer(6));
        let text = "[windows.decorations]\ntitlebar_height = 29\nresize_border = 6\n\
                    buttons_left = [\"menu\"]\n";
        let mut doc: DocumentMut = text.parse().unwrap();
        apply(&mut doc, &changes(&before, &now)).unwrap();
        let back = caelum_config::Config::from_toml(&doc.to_string()).unwrap();
        let d = &back.windows.decorations;
        assert_eq!((d.titlebar_height, d.resize_border), (None, None));
        assert!(doc.to_string().contains("buttons_left"), "{doc}");
    }

    #[test]
    fn whole_config_round_trip() {
        // Every leaf of a default config written into an empty file gives
        // the default config back.
        let d = to_value(&caelum_config::Config::default());
        let empty = Value::Table(Default::default());
        let mut doc = DocumentMut::new();
        apply(&mut doc, &changes(&empty, &d)).unwrap();
        let back = caelum_config::Config::from_toml(&doc.to_string()).unwrap();
        assert_eq!(to_value(&back), d);
    }
}

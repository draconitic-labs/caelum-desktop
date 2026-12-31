//! KWin's `org.kde.KWin.VirtualDesktopManager` on `/VirtualDesktopManager`
//! over Caelum's desktops (`windows.desktops`, `windows.desktop_rows`), for
//! the Virtual Desktops page (`kcms/desktop/desktopsmodel.cpp`, kwin
//! `dbusinterface.h:179`).
//!
//! KWin's desktops carry ids; Caelum's are a list of names. The ids live
//! here, beside the names, and every edit changes both at the same index. The
//! D-Bus thread keeps this model (`settings_dbus.rs`); the compositor
//! keeps the names.

/// KWin's `VirtualDesktopManager::maximum()`.
pub const MAXIMUM: usize = 20;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Desktops {
    pub ids: Vec<String>,
    pub names: Vec<String>,
    pub rows: u32,
    /// Index of the current desktop (the compositor's).
    pub current: u32,
}

/// What an edit asks of the daemon: the new list to write, and the move of
/// windows the compositor must make.
#[derive(Clone, Debug, PartialEq)]
pub enum Edit {
    Names(Vec<String>),
    Insert { index: u32, names: Vec<String> },
    Remove { index: u32, names: Vec<String> },
    Rows(u32),
}

/// A fresh desktop id, as KWin's (a UUID in braces).
pub fn new_id() -> String {
    let uuid = std::fs::read_to_string("/proc/sys/kernel/random/uuid").unwrap_or_default();
    let uuid = uuid.trim();
    if uuid.is_empty() {
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        return format!("{{caelum-{}-{n}}}", std::process::id());
    }
    format!("{{{uuid}}}")
}

impl Desktops {
    /// Takes the configured names: ids are kept index by index, new
    /// desktops get new ids (KWin does the same for desktops kwinrc names
    /// without an `Id_N`).
    pub fn set_names(&mut self, names: &[String]) {
        let names: Vec<String> = if names.is_empty() {
            vec!["Desktop 1".to_owned()]
        } else {
            names.to_vec()
        };
        self.ids.truncate(names.len());
        while self.ids.len() < names.len() {
            self.ids.push(new_id());
        }
        self.names = names;
        self.current = self.current.min(self.names.len() as u32 - 1);
    }

    pub fn count(&self) -> u32 {
        self.names.len() as u32
    }

    pub fn index_of(&self, id: &str) -> Option<usize> {
        self.ids.iter().position(|i| i == id)
    }

    /// `(uss)`: position (0-based), id, name.
    pub fn data(&self, i: usize) -> (u32, String, String) {
        (i as u32, self.ids[i].clone(), self.names[i].clone())
    }

    pub fn list(&self) -> Vec<(u32, String, String)> {
        (0..self.names.len()).map(|i| self.data(i)).collect()
    }

    /// The current desktop's id.
    pub fn current_id(&self) -> String {
        self.ids
            .get(self.current as usize)
            .cloned()
            .unwrap_or_default()
    }

    /// `createDesktop(position, name)`: KWin clamps the position to the
    /// count and names an unnamed desktop "Desktop N".
    pub fn create(&mut self, position: u32, name: &str) -> Option<(Edit, String)> {
        if self.names.len() >= MAXIMUM {
            return None;
        }
        let p = (position as usize).min(self.names.len());
        let name = if name.is_empty() {
            format!("Desktop {}", p + 1)
        } else {
            name.to_owned()
        };
        let id = new_id();
        self.ids.insert(p, id.clone());
        self.names.insert(p, name);
        if self.current as usize >= p {
            self.current += 1;
        }
        Some((
            Edit::Insert {
                index: p as u32,
                names: self.names.clone(),
            },
            id,
        ))
    }

    /// `removeDesktop(id)`: never the last one (KWin).
    pub fn remove(&mut self, id: &str) -> Option<Edit> {
        let i = self.index_of(id)?;
        if self.names.len() == 1 {
            return None;
        }
        self.ids.remove(i);
        self.names.remove(i);
        let c = self.current as usize;
        if c > i || (c == i && c == self.names.len()) {
            self.current -= 1;
        }
        Some(Edit::Remove {
            index: i as u32,
            names: self.names.clone(),
        })
    }

    pub fn rename(&mut self, id: &str, name: &str) -> Option<Edit> {
        let i = self.index_of(id)?;
        if self.names[i] == name {
            return None;
        }
        self.names[i] = name.to_owned();
        Some(Edit::Names(self.names.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(n: usize) -> Desktops {
        let mut d = Desktops {
            rows: 1,
            ..Default::default()
        };
        let names: Vec<String> = (1..=n).map(|i| format!("D{i}")).collect();
        d.set_names(&names);
        d
    }

    #[test]
    fn ids_follow_their_desktops() {
        let mut x = d(3);
        let (b, c) = (x.ids[1].clone(), x.ids[2].clone());
        let (edit, new) = x.create(1, "New").unwrap();
        assert_eq!(
            edit,
            Edit::Insert {
                index: 1,
                names: vec!["D1".into(), "New".into(), "D2".into(), "D3".into()]
            }
        );
        assert_eq!(x.ids[1], new);
        assert_eq!((x.ids[2].clone(), x.ids[3].clone()), (b.clone(), c.clone()));
        let edit = x.remove(&b).unwrap();
        assert_eq!(
            edit,
            Edit::Remove {
                index: 2,
                names: vec!["D1".into(), "New".into(), "D3".into()]
            }
        );
        assert_eq!(x.ids[2], c);
        assert_eq!(x.ids.len(), x.names.len());
    }

    #[test]
    fn current_follows_kwin() {
        // Removing the current desktop: the one that takes its place, or
        // the new last one (VirtualDesktopManager::removeVirtualDesktop).
        let mut x = d(3);
        x.current = 1;
        let id = x.ids[1].clone();
        x.remove(&id);
        assert_eq!(x.current, 1);
        let mut x = d(3);
        x.current = 2;
        let id = x.ids[2].clone();
        x.remove(&id);
        assert_eq!(x.current, 1);
        // Removing one before it shifts it down.
        let mut x = d(3);
        x.current = 2;
        let id = x.ids[0].clone();
        x.remove(&id);
        assert_eq!(x.current, 1);
        // Inserting before it shifts it up.
        let mut x = d(3);
        x.current = 1;
        x.create(0, "");
        assert_eq!(x.current, 2);
        assert_eq!(x.names[0], "Desktop 1");
    }

    #[test]
    fn limits() {
        let mut x = d(1);
        let id = x.ids[0].clone();
        assert!(x.remove(&id).is_none());
        let mut x = d(MAXIMUM);
        assert!(x.create(0, "x").is_none());
        let mut x = d(2);
        let (e, _) = x.create(99, "end").unwrap();
        assert_eq!(
            e,
            Edit::Insert {
                index: 2,
                names: vec!["D1".into(), "D2".into(), "end".into()]
            }
        );
    }
}

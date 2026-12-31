//! A search result's action in a page: open an application or an address.

use super::Run;

pub fn execute(run: &Run) -> Result<(), String> {
    match run {
        Run::App { id, .. } => crate::web::launch_app(id, &[]),
        Run::Open(uri) | Run::Reveal(uri) => crate::web::open_address(uri),
        other => return Err(format!("nothing here runs {other:?}")),
    }
    Ok(())
}

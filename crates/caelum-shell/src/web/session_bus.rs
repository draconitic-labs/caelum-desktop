//! No other program asks this session to end.

use caelum_config::Action;

#[derive(Clone, Debug, PartialEq)]
pub enum Call {
    Action(Action),
    SaveSession,
}

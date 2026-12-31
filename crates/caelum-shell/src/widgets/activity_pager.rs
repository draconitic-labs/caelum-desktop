//! `activity_pager`: the pager's drawing, one cell per activity. See
//! [`super::pager`].

use crate::widget::{Context, Widget};

pub fn new(cx: &Context) -> Box<dyn Widget> {
    super::pager::new_activities(cx)
}

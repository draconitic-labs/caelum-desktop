//! Requests go straight to the page, which plays the compositor's part.

use caelum_ipc::Request;

#[derive(Clone, Default)]
pub struct Outbox;

pub struct Sender;

impl Outbox {
    pub fn borrow_mut(&self) -> Sender {
        Sender
    }
}

impl Sender {
    pub fn push_back(&mut self, r: Request) {
        crate::web::send_request(&r);
    }
    pub fn clear(&mut self) {}
    pub fn drain<R>(&mut self, _: R) -> std::iter::Empty<Request> {
        std::iter::empty()
    }
}

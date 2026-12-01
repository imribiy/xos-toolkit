use std::sync::Arc;

use xos_core::Page;

mod logic;
mod page;

pub use page::SetupPage;

pub fn pages() -> Vec<Arc<dyn Page>> {
    vec![Arc::new(SetupPage::new())]
}

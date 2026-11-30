use std::sync::Arc;

use crate::languages::Memos;

thread_local! {
    static MEMOS: Arc<Memos> = Arc::default();
}

pub(crate) fn memos() -> Arc<Memos> {
    MEMOS.with(Arc::clone)
}

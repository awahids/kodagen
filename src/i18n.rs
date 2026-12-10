// UI language: Indonesian (default) or English. `tr("id", "en")` picks one text for literals,
// `trf!("id {x}", "en {x}")` does the same for formatted text.
use std::sync::atomic::{AtomicBool, Ordering};

static EN: AtomicBool = AtomicBool::new(false);

pub fn set_en(en: bool) {
    EN.store(en, Ordering::Relaxed);
}

pub fn is_en() -> bool {
    EN.load(Ordering::Relaxed)
}

pub fn tr(id: &'static str, en: &'static str) -> &'static str {
    if is_en() { en } else { id }
}

#[macro_export]
macro_rules! trf {
    ($id:literal, $en:literal $(, $arg:expr)* $(,)?) => {
        if $crate::i18n::is_en() { format!($en $(, $arg)*) } else { format!($id $(, $arg)*) }
    };
}

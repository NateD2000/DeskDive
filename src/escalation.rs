//! Fork: hands the rest of a task to a stronger brain model after repeated
//! failures or a confirmation. The owner sets it; the HTTP brain and the
//! session meter read it on each request.
// shortcut: one process-wide slot, since a process runs one session; move it
// into the owner/brain binding if several sessions ever share a process.
use std::sync::Mutex;

static ACTIVE: Mutex<Option<String>> = Mutex::new(None);

pub fn set(model: Option<String>) {
    *ACTIVE.lock().unwrap() = model;
}

pub fn model() -> Option<String> {
    ACTIVE.lock().unwrap().clone()
}

/// Two failed or blocked steps in one task, or any confirmation, escalate.
pub fn should_escalate(failures: usize, reviewing: bool) -> bool {
    reviewing || failures >= 2
}

#[cfg(test)]
mod tests {
    #[test]
    fn escalates_on_the_second_failure_or_a_confirmation() {
        assert!(!super::should_escalate(1, false));
        assert!(super::should_escalate(2, false));
        assert!(super::should_escalate(0, true));
    }
}

use std::cell::Cell;

use substructure_host::Database;

#[test]
fn a_session_store_passes_the_store_kit() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(dir.path().join("sessions.db")).unwrap();
    let sessions = Cell::new(0);

    substructure::check_store(|| {
        sessions.set(sessions.get() + 1);
        db.session(&format!("session {}", sessions.get()))
    });
}

use std::fs::File;
use std::io;
use std::path::Path;

use omtalk_xmpp::BareJid;

/// One client per stored device, across the TUI and CLI. Keep the returned file
/// open while using the account. Use the existing TUI lock names for compatibility.
pub fn lock_account(db: &Path, account: &BareJid) -> io::Result<File> {
    let db = match db.canonicalize() {
        Ok(path) => path,
        Err(e) if e.kind() == io::ErrorKind::NotFound => db.to_owned(),
        Err(e) => return Err(e),
    };
    let parent = db.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let mut name = db.file_stem().unwrap_or_default().to_owned();
    name.push(format!(".{account}.lock"));
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(parent.join(name))?;
    file.try_lock()?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_lock_is_shared_across_clients_and_scoped_to_the_database_and_jid() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("test.db");
        let alice = "alice@test".parse().unwrap();
        let lock = lock_account(&db, &alice).unwrap();
        let _bob = lock_account(&db, &"bob@test".parse().unwrap()).unwrap();
        let _other = lock_account(&dir.path().join("second.db"), &alice).unwrap();
        assert_eq!(
            lock_account(&db, &"Alice@Test".parse().unwrap())
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        drop(lock);
        assert!(lock_account(&db, &alice).is_ok());
    }
}

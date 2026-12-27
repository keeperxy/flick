use std::path::{Path, PathBuf};

/// A concurrent fork can inherit a writer until exec, making a freshly
/// written executable fail with ETXTBSY. Execute a read-only launcher and
/// let the shell read the per-test behavior as data.
pub(super) fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(dir.join(format!("{name}.body")), body).unwrap();
    if !path.exists() {
        let launcher =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../flick-core/tests/support/run.sh");
        std::os::unix::fs::symlink(launcher, &path).unwrap();
    }
    path
}

//! Helpers shared by the unit tests of more than one module.

use std::path::Path;

/// Write an executable script that the test then runs.
///
/// Do not write such a file with `std::fs::write`. Tests run on threads of one
/// process. A child that another test forks during the write holds a copy of
/// the write descriptor until its exec, and Linux refuses to run a file that
/// is open for writing: the test fails with ETXTBSY, "Text file busy"
/// (vikunja #1817). Here a child process writes the file, so this process
/// never has a write descriptor that another fork can copy.
#[cfg(unix)]
pub(crate) fn write_executable(path: &Path, contents: &str) {
    use std::os::unix::fs::PermissionsExt;
    let output = std::process::Command::new("/bin/sh")
        .args(["-c", r#"printf %s "$2" > "$1""#, "sh"])
        .arg(path)
        .arg(contents)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "write {}: {}",
        path.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(not(unix))]
pub(crate) fn write_executable(path: &Path, contents: &str) {
    std::fs::write(path, contents).unwrap();
}

#[cfg(all(test, unix))]
mod tests {
    use super::write_executable;

    #[test]
    fn write_executable_writes_a_script_that_runs() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("script");
        let contents = "#!/bin/sh\nprintf '%s\\n' \"100% \\$1\"\n";
        write_executable(&script, contents);
        assert_eq!(std::fs::read_to_string(&script).unwrap(), contents);
        let output = std::process::Command::new(&script).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&output.stdout), "100% $1\n");
    }

    /// The target is a FIFO and the contents are larger than its buffer, so
    /// the write is still in progress while this test looks at the
    /// descriptors of its own process. Only the reader may be there.
    #[cfg(target_os = "linux")]
    #[test]
    fn write_executable_opens_no_write_descriptor_in_this_process() {
        use std::io::Read;
        use std::os::unix::ffi::OsStrExt;
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().canonicalize().unwrap().join("fifo");
        let c_path = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: the path is a valid C string for the call.
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
        let contents = "x".repeat(100_000);

        std::thread::scope(|scope| {
            scope.spawn(|| write_executable(&fifo, &contents));
            // The open returns when the writer has opened the FIFO.
            let mut reader = std::fs::File::open(&fifo).unwrap();
            reader.read_exact(&mut [0]).unwrap();
            let open_here = std::fs::read_dir("/proc/self/fd")
                .unwrap()
                .filter_map(|entry| std::fs::read_link(entry.ok()?.path()).ok())
                .filter(|target| *target == fifo)
                .count();
            // Let the writer end before an assertion can fail.
            let mut rest = Vec::new();
            reader.read_to_end(&mut rest).unwrap();
            assert_eq!(rest.len(), contents.len() - 1);
            assert_eq!(open_here, 1, "only the reader may be open here");
        });
    }
}

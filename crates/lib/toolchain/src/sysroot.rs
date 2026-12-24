use std::{
    io,
    path::{Path, PathBuf},
    process::Command,
};

use crate::RustTool;

/// Ask the workspace's compiler where it looks for its standard library.
pub fn rustc_sysroot(cwd: &Path) -> io::Result<PathBuf> {
    let stdout = checked_output(RustTool::Rustc.command(cwd).args(["--print", "sysroot"]))?;
    let sysroot = str::from_utf8(&stdout)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let path = Path::new(sysroot.trim());
    if !path.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "expected an absolute sysroot path, got `{}`",
                path.display()
            ),
        ));
    }
    Ok(path.to_path_buf())
}

/// Ask rustup to install the sources for the toolchain selected in this directory.
pub fn install_rust_src(cwd: &Path) -> io::Result<()> {
    checked_output(
        RustTool::Rustup
            .command(cwd)
            .args(["component", "add", "rust-src"]),
    )?;
    Ok(())
}

fn checked_output(command: &mut Command) -> io::Result<Vec<u8>> {
    let output = command.output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(io::Error::other(format!(
            "{}: {}",
            output.status,
            stderr.trim()
        )));
    }
    Ok(output.stdout)
}

use std::{collections::BTreeMap, env, fs, path::Path};

use crate::RustTool;

#[test]
fn tools_use_the_launch_environment_and_working_directory() {
    let workspace = tempfile::tempdir().unwrap();
    let root = workspace.path();
    let executable = |name: &str| {
        let path = root.join(name).with_extension(env::consts::EXE_EXTENSION);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;

            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        path
    };
    let proxy = executable("home/bin/cargo");
    let rustup = executable("home/bin/rustup");
    let system = executable("tools/cargo");
    let user = executable("user/.cargo/bin/cargo");

    // Override the parent process's CARGO and PATH, including when Cargo runs this test.
    let path_key = if cfg!(windows) { "Path" } else { "PATH" };
    let mut env = BTreeMap::from([
        ("CARGO".to_owned(), String::new()),
        ("CARGO_HOME".to_owned(), "home".to_owned()),
        (path_key.to_owned(), String::new()),
        ("RUSTUP".to_owned(), "wrapper".to_owned()),
    ]);
    let cargo = RustTool::Cargo.command_with_env(root, &env);
    assert_eq!(cargo.get_current_dir(), Some(root));
    assert_eq!(cargo.get_program(), proxy);
    assert_eq!(
        RustTool::Rustup.command_with_env(root, &env).get_program(),
        rustup
    );

    env.insert("CARGO_HOME".to_owned(), String::new());
    let home_key = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    env.insert(home_key.to_owned(), "user".to_owned());
    assert_eq!(
        RustTool::Cargo.command_with_env(root, &env).get_program(),
        user
    );

    env.insert(path_key.to_owned(), "tools".to_owned());
    let on_path = if cfg!(unix) {
        Path::new("cargo")
    } else {
        &system
    };
    assert_eq!(
        RustTool::Cargo.command_with_env(root, &env).get_program(),
        on_path
    );

    env.insert("CARGO".to_owned(), "wrapper".to_owned());
    assert_eq!(
        RustTool::Cargo.command_with_env(root, &env).get_program(),
        "wrapper"
    );
}

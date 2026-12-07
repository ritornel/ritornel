use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;

use super::super::{Server, accepts, credential, rotate, run, scratch, serve};

#[test]
fn a_loose_secret_stops_startup_and_prints_its_shell_command() {
    let scratch = scratch();
    let root = scratch.0.join("Desk's library");
    Server::start(&root, &[]).stop(&root);
    let token = credential(&root);
    assert_eq!(
        fs::metadata(&root).unwrap().permissions().mode() & 0o777,
        0o700
    );
    for (name, mode) in [("credential", 0o640), ("lastfm.env", 0o601)] {
        let path = root.join(name);
        if name == "lastfm.env" {
            fs::write(&path, "SCROBL_API_SECRET=invented").unwrap();
        }
        // A stale server.json from a dead server is removed as soon as the
        // lock is taken, even when startup stops on loose secret permissions.
        fs::write(root.join("server.json"), "stale").unwrap();
        fs::set_permissions(&path, Permissions::from_mode(mode)).unwrap();
        let mut cmd = serve(&root, &[]);
        cmd.env("RITORNEL_LASTFM_API_KEY", "override")
            .env("RITORNEL_LASTFM_API_SECRET", "override");
        let refused = run(cmd);
        assert_eq!(refused.code, Some(1), "{refused:?}");
        assert_eq!(refused.stderr.lines().count(), 1, "{refused:?}");
        let line = refused.stderr.trim_end();
        let fix = line
            .split_once("; run: ")
            .unwrap_or_else(|| panic!("expected `; run: ` in {line}"))
            .1;
        assert_eq!(
            fix,
            format!(
                "chmod 600 '{}'",
                path.display().to_string().replace('\'', "'\\''")
            )
        );
        assert!(
            std::process::Command::new("sh")
                .args(["-c", fix])
                .status()
                .unwrap()
                .success()
        );
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(!root.join("server.json").exists());
        assert_eq!(credential(&root), token);
        assert!(accepts(&root, &token));
    }
    Server::start(&root, &[]).stop(&root);
}

#[test]
fn credential_rotate_replaces_a_loose_credential_with_owner_only_mode() {
    let scratch = scratch();
    let root = scratch.data_dir();
    Server::start(&root, &[]).stop(&root);
    let old = credential(&root);
    let path = root.join("credential");
    fs::set_permissions(&path, Permissions::from_mode(0o644)).unwrap();

    // Startup refuses the loose credential.
    let refused = run(serve(&root, &[]));
    assert_eq!(refused.code, Some(1), "{refused:?}");

    // Rotating replaces it atomically with a 0600 file and revokes the old token.
    let rotated = run(rotate(&root));
    assert_eq!(rotated.code, Some(0), "{rotated:?}");
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let fresh = credential(&root);
    assert_ne!(fresh, old);
    assert!(accepts(&root, &fresh));
    assert!(!accepts(&root, &old));

    Server::start(&root, &[]).stop(&root);
}

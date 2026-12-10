use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use revry_cloud::{
    CloudError, NasForm, NasKind, NasSecret, OAuthCredentials, OAuthProvider, Progress, Question,
    Rclone, parse_progress_line, remote_label,
};

/// Tests that write a fake rclone script run one at a time. A test that
/// forks while another test writes a script lets the child hold the write
/// handle until its exec, and the exec of the script then fails with
/// ETXTBSY ("Text file busy").
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

fn fake() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-rclone.sh")
}

fn setup() -> (tempfile::TempDir, Rclone) {
    let dir = tempfile::tempdir().unwrap();
    let rc = Rclone::new(fake(), dir.path().join("revry/rclone.conf")).unwrap();
    (dir, rc)
}

fn calls(dir: &tempfile::TempDir) -> String {
    fs::read_to_string(dir.path().join("revry/calls.log")).unwrap_or_default()
}

#[test]
fn config_file_is_private() {
    let _serial = serial();
    let (_d, rc) = setup();
    let mode = fs::metadata(rc.config_file()).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
}

#[test]
fn oauth_dropbox_walks_state_machine_and_exposes_url() {
    let _serial = serial();
    let (d, rc) = setup();
    let mut urls = Vec::new();
    let remote = rc
        .connect_oauth(
            OAuthProvider::Dropbox,
            &OAuthCredentials::default(),
            &mut |u| urls.push(u.to_string()),
        )
        .unwrap();
    assert_eq!(remote, "revry_dropbox");
    assert_eq!(urls, vec!["http://127.0.0.1:53682/auth?state=abc123"]);
    let log = calls(&d);
    assert!(log.contains("config create revry_dropbox dropbox --non-interactive"));
    assert!(log.contains(
        "config update revry_dropbox --continue --state *oauth-islocal,,, --result true --non-interactive"
    ));
}

#[test]
fn oauth_onedrive_answers_follow_up_question_with_default() {
    let _serial = serial();
    let (d, rc) = setup();
    rc.connect_oauth(
        OAuthProvider::OneDrive,
        &OAuthCredentials::default(),
        &mut |_| {},
    )
    .unwrap();
    assert!(calls(&d).contains("--state *choose,,, --result onedrive"));
}

#[test]
fn drive_without_credentials_is_a_clear_error() {
    let _serial = serial();
    let (d, rc) = setup();
    let err = rc
        .connect_oauth(
            OAuthProvider::Drive,
            &OAuthCredentials::default(),
            &mut |_| {},
        )
        .unwrap_err();
    assert!(matches!(err, CloudError::DriveCredentialsRequired));
    assert!(err.to_string().contains("client ID"));
    assert!(calls(&d).is_empty(), "rclone must not run");
}

#[test]
fn drive_with_credentials_passes_them_to_create() {
    let _serial = serial();
    let (d, rc) = setup();
    let creds = OAuthCredentials {
        client_id: Some("my-id".into()),
        client_secret: Some("my-secret".into()),
    };
    rc.connect_oauth(OAuthProvider::Drive, &creds, &mut |_| {})
        .unwrap();
    let log = calls(&d);
    assert!(!log.contains("my-secret"));
    assert!(!log.contains("config create revry_drive drive client_id="));
    assert!(log.contains("env_drive_client_id=my-id"));
    assert!(log.contains("env_drive_client_secret=set"));
    let cfg = fs::read_to_string(rc.config_file()).unwrap();
    assert!(cfg.contains("[revry_drive]"));
    assert!(cfg.contains("client_id = my-id"));
    assert!(cfg.contains("client_secret = my-secret"));
    assert_eq!(
        fs::metadata(rc.config_file()).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(!format!("{creds:?}").contains("my-secret"));
}

#[test]
fn oauth_timeout_kills_nothing_when_fast_enough() {
    let _serial = serial();
    let (_d, rc) = setup();
    let rc = rc.with_oauth_timeout(Duration::from_secs(10));
    assert!(
        rc.connect_oauth(
            OAuthProvider::Dropbox,
            &OAuthCredentials::default(),
            &mut |_| {}
        )
        .is_ok()
    );
}

#[test]
fn question_answers() {
    let _serial = serial();
    let q = Question::parse(
        r#"{"State":"s","Option":{"Name":"config_is_local","DefaultStr":"true"},"Error":"","Result":""}"#,
    )
    .unwrap();
    assert_eq!(q.answer().unwrap(), "true");
    let q = Question::parse(
        r#"{"State":"s","Option":{"Name":"pick","DefaultStr":"","Examples":[{"Value":"a"},{"Value":"b"}]},"Error":""}"#,
    )
    .unwrap();
    assert_eq!(q.answer().unwrap(), "a");
    let q = Question::parse(
        r#"{"State":"s","Option":{"Name":"config_token","DefaultStr":""},"Error":""}"#,
    )
    .unwrap();
    assert!(matches!(q.answer(), Err(CloudError::OAuth(_))));
    let q = Question::parse(r#"{"State":"","Option":null,"Error":"","Result":""}"#).unwrap();
    assert!(q.is_done());
}

#[test]
fn sftp_password_is_obscured_and_never_plain() {
    let _serial = serial();
    let (d, rc) = setup();
    let form = NasForm {
        kind: NasKind::Sftp,
        host: "nas.lan".into(),
        user: "me".into(),
        secret: NasSecret::Password("hunter2".into()),
        path: "clips".into(),
    };
    let remote = rc.add_nas(&form).unwrap();
    assert_eq!(remote, "revry_sftp");
    let log = calls(&d);
    assert!(log.contains("obscure"));
    assert!(!log.contains("hunter2"));
    assert!(!log.contains("uhagre2"));
    let cfg = fs::read_to_string(rc.config_file()).unwrap();
    assert!(cfg.contains("[revry_sftp]"));
    assert!(cfg.contains("host = nas.lan"));
    assert!(cfg.contains("user = me"));
    // The fake obscure is rot13: hunter2 becomes uhagre2.
    assert!(cfg.contains("pass = uhagre2"));
    assert!(!cfg.contains("hunter2"));
    assert_eq!(
        fs::metadata(rc.config_file()).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(!format!("{form:?}").contains("hunter2"));
}

#[test]
fn sftp_key_file_skips_obscure() {
    let _serial = serial();
    let (d, rc) = setup();
    let form = NasForm {
        kind: NasKind::Sftp,
        host: "nas.lan".into(),
        user: "me".into(),
        secret: NasSecret::KeyFile("/home/me/.ssh/id_ed25519".into()),
        path: String::new(),
    };
    rc.add_nas(&form).unwrap();
    let log = calls(&d);
    assert!(!log.contains("obscure"));
    let cfg = fs::read_to_string(rc.config_file()).unwrap();
    assert!(cfg.contains("key_file = /home/me/.ssh/id_ed25519"));
}

#[test]
fn webdav_smb_and_s3_params() {
    let _serial = serial();
    let (d, rc) = setup();
    let mk = |kind, host: &str| NasForm {
        kind,
        host: host.into(),
        user: "u".into(),
        secret: NasSecret::Password("abc".into()),
        path: "p".into(),
    };
    rc.add_nas(&mk(NasKind::WebDav, "https://dav.lan")).unwrap();
    rc.add_nas(&mk(NasKind::Smb, "smb.lan")).unwrap();
    rc.add_nas(&mk(NasKind::S3, "https://s3.lan")).unwrap();
    let log = calls(&d);
    assert!(!log.contains("secret_access_key"));
    assert!(!log.contains("nop"));
    let cfg = fs::read_to_string(rc.config_file()).unwrap();
    assert!(cfg.contains(
        "[revry_webdav]\ntype = webdav\nurl = https://dav.lan\nvendor = other\nuser = u\npass = nop"
    ));
    assert!(cfg.contains("[revry_smb]\ntype = smb\nhost = smb.lan\nuser = u\npass = nop"));
    assert!(cfg.contains(
        "[revry_s3]\ntype = s3\nprovider = Other\nendpoint = https://s3.lan\naccess_key_id = u\nsecret_access_key = abc"
    ));
}

#[test]
fn test_connection_ok_and_fail() {
    let _serial = serial();
    let (_d, rc) = setup();
    rc.test_connection("revry_sftp", "clips", Duration::from_secs(5))
        .unwrap();
    let err = rc
        .test_connection("revry_bad", "", Duration::from_secs(5))
        .unwrap_err();
    match err {
        CloudError::Rclone { code, message } => {
            assert_eq!(code, Some(3));
            assert!(message.contains("connection refused"));
        }
        e => panic!("wrong error: {e}"),
    }
}

#[test]
fn upload_reports_progress() {
    let _serial = serial();
    let (d, rc) = setup();
    let file = d.path().join("clip.mkv");
    fs::write(&file, b"x").unwrap();
    let mut seen: Vec<Progress> = Vec::new();
    rc.upload(
        &file,
        "revry_dropbox",
        "/Revry/",
        &mut |p| seen.push(p),
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].percent(), 50);
    assert_eq!(seen[0].eta_secs, Some(2));
    assert_eq!(seen[1].percent(), 100);
    assert_eq!(seen[1].eta_secs, None);
    assert!(calls(&d).contains("copyto revry_dropbox:Revry/clip.mkv"));
}

#[test]
fn upload_failure_reports_rclone_error() {
    let _serial = serial();
    let (d, rc) = setup();
    let file = d.path().join("fail.mkv");
    fs::write(&file, b"x").unwrap();
    let err = rc
        .upload(&file, "r", "", &mut |_| {}, &AtomicBool::new(false))
        .unwrap_err();
    assert!(err.to_string().contains("permission denied"));
}

#[test]
fn progress_line_parsing() {
    let _serial = serial();
    assert!(parse_progress_line("not json").is_none());
    assert!(parse_progress_line(r#"{"level":"info","msg":"x"}"#).is_none());
    let p = parse_progress_line(r#"{"stats":{"bytes":10,"totalBytes":40,"speed":5.5,"eta":null}}"#)
        .unwrap();
    assert_eq!(p.percent(), 25);
    assert_eq!(p.eta_secs, None);
    let z = parse_progress_line(r#"{"stats":{"bytes":0,"totalBytes":0}}"#).unwrap();
    assert_eq!(z.percent(), 0);
}

#[test]
fn remotes_list_add_and_remove() {
    let _serial = serial();
    let (_d, rc) = setup();
    assert!(rc.list_remotes().unwrap().is_empty());
    rc.connect_oauth(
        OAuthProvider::Dropbox,
        &OAuthCredentials::default(),
        &mut |_| {},
    )
    .unwrap();
    rc.add_nas(&NasForm {
        kind: NasKind::Sftp,
        host: "nas.local".into(),
        user: "me".into(),
        secret: NasSecret::Password("pw".into()),
        path: "/clips".into(),
    })
    .unwrap();
    assert_eq!(rc.list_remotes().unwrap(), ["revry_dropbox", "revry_sftp"]);
    rc.remove_remote("revry_dropbox").unwrap();
    assert_eq!(rc.list_remotes().unwrap(), ["revry_sftp"]);
}

#[test]
fn upload_cancel_kills_the_child() {
    let _serial = serial();
    let (d, rc) = setup();
    let file = d.path().join("slow.mkv");
    fs::write(&file, b"x").unwrap();
    let cancel = AtomicBool::new(false);
    let mut seen = 0;
    let start = Instant::now();
    let err = rc
        .upload(
            &file,
            "r",
            "",
            &mut |_| {
                seen += 1;
                cancel.store(true, Ordering::Relaxed);
            },
            &cancel,
        )
        .unwrap_err();
    assert!(matches!(err, CloudError::Cancelled));
    assert_eq!(err.to_string(), "upload cancelled");
    assert!(seen >= 1);
    assert!(start.elapsed() < Duration::from_secs(2));
    let log = calls(&d);
    let pid = log
        .lines()
        .find_map(|l| l.strip_prefix("pid "))
        .expect("fake rclone logged its pid");
    assert!(!Path::new("/proc").join(pid).exists());
}

#[test]
fn remote_labels() {
    let _serial = serial();
    assert_eq!(remote_label("revry_drive"), "Google Drive");
    assert_eq!(remote_label("revry_dropbox"), "Dropbox");
    assert_eq!(remote_label("revry_onedrive"), "OneDrive");
    assert_eq!(remote_label("revry_sftp"), "SFTP");
    assert_eq!(remote_label("revry_webdav"), "WebDAV");
    assert_eq!(remote_label("revry_smb"), "SMB");
    assert_eq!(remote_label("revry_s3"), "S3");
    assert_eq!(remote_label("mine"), "mine");
    assert_eq!(OAuthProvider::OneDrive.label(), "OneDrive");
    assert_eq!(NasKind::ALL.len(), 4);
}

/// A one-shot fake link host on 127.0.0.1. It takes one request, answers
/// `reply` and returns the request bytes.
fn fake_host(status: u16, reply: &'static str) -> (String, std::thread::JoinHandle<Vec<u8>>) {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/api.php", listener.local_addr().unwrap());
    let handle = std::thread::spawn(move || {
        let (mut conn, _) = listener.accept().unwrap();
        let mut req = Vec::new();
        let mut buf = [0u8; 8192];
        loop {
            let n = conn.read(&mut buf).unwrap();
            req.extend_from_slice(&buf[..n]);
            let text = String::from_utf8_lossy(&req).to_string();
            if let Some(end) = text.find("\r\n\r\n") {
                let len = text
                    .to_lowercase()
                    .split("content-length: ")
                    .nth(1)
                    .and_then(|r| r.split("\r\n").next()?.parse::<usize>().ok())
                    .unwrap_or(0);
                if req.len() >= end + 4 + len {
                    break;
                }
            }
            if n == 0 {
                break;
            }
        }
        let _ = write!(
            conn,
            "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
            reply.len()
        );
        req
    });
    (url, handle)
}

#[test]
fn share_posts_multipart_and_returns_the_link() {
    let _serial = serial();
    use revry_cloud::{Expiry, ShareHost, ShareHosts};
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("clip.mp4");
    fs::write(&file, b"VIDEOBYTES").unwrap();
    let (url, server) = fake_host(200, "https://litter.catbox.moe/ab12.mp4\n");
    let hosts = ShareHosts {
        litterbox: url,
        ..Default::default()
    };
    let mut last = None;
    let link = revry_cloud::share(
        &hosts,
        ShareHost::Litterbox(Expiry::Hour1),
        &file,
        &mut |p| last = Some(p),
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(link, "https://litter.catbox.moe/ab12.mp4");
    let last = last.unwrap();
    assert_eq!((last.bytes, last.percent()), (10, 100));
    let req = String::from_utf8(server.join().unwrap()).unwrap();
    assert!(req.starts_with("POST /api.php"));
    assert!(req.contains("multipart/form-data; boundary="));
    assert!(req.contains("name=\"time\"\r\n\r\n1h\r\n"));
    assert!(req.contains("name=\"fileToUpload\"; filename=\"clip.mp4\""));
    assert!(req.contains("\r\n\r\nVIDEOBYTES\r\n--"));
}

#[test]
fn share_reports_a_host_refusal_and_a_cancel() {
    let _serial = serial();
    use revry_cloud::{ShareHost, ShareHosts};
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("clip.mp4");
    fs::write(&file, b"x").unwrap();
    let (url, server) = fake_host(412, "No file");
    let hosts = ShareHosts {
        catbox: url,
        ..Default::default()
    };
    let err = revry_cloud::share(
        &hosts,
        ShareHost::Catbox,
        &file,
        &mut |_| {},
        &AtomicBool::new(false),
    )
    .unwrap_err();
    server.join().unwrap();
    assert!(err.to_string().contains("HTTP 412"), "{err}");
    // A cancel before the body ends the call with `Cancelled`.
    let (url, _server) = fake_host(200, "https://x.y/a");
    let hosts = ShareHosts {
        catbox: url,
        ..Default::default()
    };
    let err = revry_cloud::share(
        &hosts,
        ShareHost::Catbox,
        &file,
        &mut |_| {},
        &AtomicBool::new(true),
    )
    .unwrap_err();
    assert!(matches!(err, CloudError::Cancelled));
}

/// Manual check against the real Litterbox: `REVRY_SHARE_FILE=<file> cargo test
/// -p revry-cloud --test cloud share_real -- --ignored --nocapture`.
#[test]
#[ignore = "uses the network"]
fn share_real_litterbox() {
    let _serial = serial();
    use revry_cloud::{Expiry, ShareHost, ShareHosts};
    let file = std::env::var("REVRY_SHARE_FILE").expect("set REVRY_SHARE_FILE");
    let link = revry_cloud::share(
        &ShareHosts::default(),
        ShareHost::Litterbox(Expiry::Hour1),
        Path::new(&file),
        &mut |_| {},
        &AtomicBool::new(false),
    )
    .unwrap();
    println!("LINK {link}");
}

fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let p = dir.join(name);
    fs::write(&p, body).unwrap();
    fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
    p
}

#[test]
fn rejects_invalid_remote_names_and_allows_dash_filename() {
    let _serial = serial();
    let (d, rc) = setup();
    let dash_file = d.path().join("-clip.mkv");
    fs::write(&dash_file, b"x").unwrap();

    for bad in ["", "-flag", "a:b", "a,b=1", "a/b", "a\\b", "a b", "a\nb"] {
        assert!(matches!(rc.remove_remote(bad), Err(CloudError::Parse(_))));
        assert!(matches!(
            rc.test_connection(bad, "", Duration::from_secs(1)),
            Err(CloudError::Parse(_))
        ));
        assert!(matches!(
            rc.upload(&dash_file, bad, "", &mut |_| {}, &AtomicBool::new(false)),
            Err(CloudError::Parse(_))
        ));
    }

    let mut seen = Vec::new();
    rc.upload(
        &dash_file,
        "revry_dropbox",
        "",
        &mut |p| seen.push(p),
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(seen.len(), 2);
}

#[test]
fn upload_survives_non_utf8_stderr() {
    let _serial = serial();
    let (d, rc) = setup();
    let file = d.path().join("nonutf8.mkv");
    fs::write(&file, b"x").unwrap();
    let mut seen = Vec::new();
    rc.upload(
        &file,
        "revry_dropbox",
        "",
        &mut |p| seen.push(p),
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[1].percent(), 100);
}

#[test]
fn oauth_survives_non_utf8_stderr() {
    let _serial = serial();
    let d = tempfile::tempdir().unwrap();
    let bin = write_script(
        d.path(),
        "rclone",
        r#"#!/bin/sh
printf 'bad\377\376bytes\n' >&2
echo '2026/12/08 03:38:03 NOTICE: If your browser doesn'\''t open automatically go to the following link: http://127.0.0.1:53682/auth?state=ok' >&2
echo '{"State":"","Option":null,"Error":"","Result":""}'
"#,
    );
    let rc = Rclone::new(bin, d.path().join("revry/rclone.conf")).unwrap();
    let mut urls = Vec::new();
    let remote = rc
        .connect_oauth(
            OAuthProvider::Dropbox,
            &OAuthCredentials::default(),
            &mut |u| urls.push(u.to_string()),
        )
        .unwrap();
    assert_eq!(remote, "revry_dropbox");
    assert_eq!(urls, vec!["http://127.0.0.1:53682/auth?state=ok"]);
}

#[test]
fn oauth_and_nas_preserve_existing_remote_on_failure() {
    let _serial = serial();
    let d = tempfile::tempdir().unwrap();
    let cfg_path = d.path().join("revry/rclone.conf");
    let rc_ok = Rclone::new(fake(), &cfg_path).unwrap();
    rc_ok
        .connect_oauth(
            OAuthProvider::Dropbox,
            &OAuthCredentials::default(),
            &mut |_| {},
        )
        .unwrap();
    let before = fs::read_to_string(&cfg_path).unwrap();

    let failing = write_script(
        d.path(),
        "fail-rclone",
        r#"#!/bin/sh
shift 2
if [ "$1" = "config" ] && [ "$2" = "create" ]; then
  echo '[{"State":"*oauth-islocal,,,"}]' > /dev/null
  echo '{"State":"*oauth-islocal,,,","Option":{"Name":"config_is_local","DefaultStr":"true"},"Error":""}'
  exit 0
fi
echo "oauth aborted" >&2
exit 1
"#,
    );
    let rc_fail = Rclone::new(failing, &cfg_path).unwrap();
    let err = rc_fail
        .connect_oauth(
            OAuthProvider::Dropbox,
            &OAuthCredentials::default(),
            &mut |_| {},
        )
        .unwrap_err();
    assert!(matches!(err, CloudError::Rclone { code: Some(1), .. }));
    assert_eq!(fs::read_to_string(&cfg_path).unwrap(), before);
    assert_eq!(rc_ok.list_remotes().unwrap(), vec!["revry_dropbox"]);

    let bad_nas = NasForm {
        kind: NasKind::Sftp,
        host: "bad\nhost".into(),
        user: "u".into(),
        secret: NasSecret::Password("pw".into()),
        path: String::new(),
    };
    assert!(matches!(rc_ok.add_nas(&bad_nas), Err(CloudError::Parse(_))));
    assert_eq!(fs::read_to_string(&cfg_path).unwrap(), before);
}

#[test]
fn oauth_nonzero_exit_with_empty_json_fails() {
    let _serial = serial();
    let d = tempfile::tempdir().unwrap();
    let bin = write_script(
        d.path(),
        "rclone",
        r#"#!/bin/sh
echo '{}'
echo 'auth failed' >&2
exit 1
"#,
    );
    let rc = Rclone::new(bin, d.path().join("revry/rclone.conf")).unwrap();
    let err = rc
        .connect_oauth(
            OAuthProvider::Dropbox,
            &OAuthCredentials::default(),
            &mut |_| {},
        )
        .unwrap_err();
    match err {
        CloudError::Rclone { code, message } => {
            assert_eq!(code, Some(1));
            assert!(message.contains("auth failed"));
        }
        other => panic!("wrong error: {other}"),
    }
}

#[test]
fn share_rejects_redirects_and_directories() {
    let _serial = serial();
    use revry_cloud::{ShareHost, ShareHosts};
    let dir = tempfile::tempdir().unwrap();
    let err = revry_cloud::share(
        &ShareHosts::default(),
        ShareHost::Catbox,
        dir.path(),
        &mut |_| {},
        &AtomicBool::new(false),
    )
    .unwrap_err();
    assert!(err.to_string().contains("regular files"), "{err}");

    let file = dir.path().join("clip.mp4");
    fs::write(&file, b"x").unwrap();
    let (url, server) = fake_host(302, "https://evil.example/a");
    let hosts = ShareHosts {
        catbox: url,
        ..Default::default()
    };
    let err = revry_cloud::share(
        &hosts,
        ShareHost::Catbox,
        &file,
        &mut |_| {},
        &AtomicBool::new(false),
    )
    .unwrap_err();
    server.join().unwrap();
    assert!(err.to_string().contains("HTTP 302"), "{err}");
}

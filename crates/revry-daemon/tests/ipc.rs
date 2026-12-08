use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use revry_core::ipc::{Request, Response, StatusInfo, read_frame, write_frame};
use revry_daemon::{State, bind, serve};

fn call(stream: &mut UnixStream, req: &Request) -> Response {
    write_frame(stream, req).unwrap();
    read_frame(stream).unwrap()
}

#[test]
fn server_answers_every_request() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("revry").join("daemon.sock");
    let listener = bind(&path).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let state = Arc::new(Mutex::new(State::default()));
    let server = {
        let (state, stop) = (Arc::clone(&state), Arc::clone(&stop));
        std::thread::spawn(move || serve(&listener, &state, &stop))
    };

    let mut c = UnixStream::connect(&path).unwrap();
    let status = |paused| {
        Response::Status(StatusInfo {
            buffering: false,
            paused,
            buffer_seconds: 0,
        })
    };
    assert_eq!(call(&mut c, &Request::Status), status(false));
    assert_eq!(call(&mut c, &Request::Clip), Response::Ok);
    assert_eq!(call(&mut c, &Request::Pause), Response::Ok);
    assert_eq!(call(&mut c, &Request::Status), status(true));
    assert_eq!(call(&mut c, &Request::Resume), Response::Ok);
    assert_eq!(call(&mut c, &Request::Status), status(false));

    // A second daemon must not take over a live socket.
    assert!(bind(&path).is_err());

    assert_eq!(call(&mut c, &Request::Shutdown), Response::Ok);
    server.join().unwrap();
    assert!(stop.load(Ordering::Relaxed));
}

#[test]
fn stale_socket_is_replaced() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("daemon.sock");
    drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
    assert!(path.exists());
    bind(&path).unwrap();
}

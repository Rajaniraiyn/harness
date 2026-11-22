//! Linux / Android: with nobody driving the epoll set, creating a registration fails fast
//! with `Unsupported` instead of hanging (SPEC §A4).

#![cfg(any(target_os = "linux", target_os = "android"))]

#[test]
fn registration_without_a_driver_is_unsupported() {
    let (reader, _writer) = std::io::pipe().expect("pipe");
    let error = rt::Ready::new(reader, rt::Interest::Read, rt::Qos::Default)
        .expect_err("no driver claimed in this process");
    assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);
    let error = rt::Timer::new(rt::Qos::Default, || {}).expect_err("no driver");
    assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);
}

use std::io;
use std::path::Path;

fn main() {
    assert!(Path::new("/runtime/dx-codemode-worker").is_file());
    // Newer Bubblewrap inserts a synthetic PWD after --clearenv.
    assert!(std::env::vars_os().all(|(name, value)| name == "PWD" && value == "/"));
    struct Raw(i32);
    impl std::os::fd::IntoRawFd for Raw {
        fn into_raw_fd(self) -> i32 {
            self.0
        }
    }
    for fd in 3..1024 {
        assert_eq!(
            nix::unistd::close(Raw(fd)),
            Err(nix::errno::Errno::EBADF),
            "fd {fd} was open"
        );
    }
    assert_eq!(std::env::current_dir().unwrap(), Path::new("/"));
    let root: Vec<_> = std::fs::read_dir("/")
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(root, ["runtime"]);
    assert!(!Path::new("/proc/self").exists());
    assert!(!Path::new("/dev/null").exists());
    assert!(std::fs::write("/not-writable", "probe").is_err());
    assert_eq!(
        std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap_err()
            .kind(),
        io::ErrorKind::PermissionDenied
    );
    assert_eq!(
        std::process::Command::new("/runtime/dx-codemode-worker")
            .spawn()
            .unwrap_err()
            .kind(),
        io::ErrorKind::WouldBlock
    );
    println!("isolated worker probe passed");
}

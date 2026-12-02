use std::{fs, io, path::Path, thread, time::Duration};

pub fn remove_directory(path: &Path) {
    for attempt in 0..=40 {
        match fs::remove_dir_all(path) {
            Ok(()) => return,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return,
            Err(_) if cfg!(windows) && attempt < 40 => thread::sleep(Duration::from_millis(50)),
            Err(error) if std::thread::panicking() => {
                eprintln!("cleanup {}: {error}", path.display());
                return;
            }
            Err(error) => panic!("cleanup {}: {error}", path.display()),
        }
    }
}

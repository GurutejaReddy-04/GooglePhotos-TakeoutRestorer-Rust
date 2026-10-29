use std::io::{self, BufRead, Write};

fn main() {
    let stdin = io::stdin();
    let mut stdout = io::stdout();

    for line in stdin.lock().lines() {
        let Ok(line) = line else {
            break;
        };
        let trimmed = line.trim();
        if trimmed == "-ver" {
            let _ = writeln!(stdout, "13.59");
            let _ = stdout.flush();
        } else if trimmed == "-execute" {
            let _ = writeln!(stdout, "1 image files updated");
            let _ = writeln!(stdout, "{{ready}}");
            let _ = stdout.flush();
        } else if trimmed == "False" {
            break;
        }
    }
}

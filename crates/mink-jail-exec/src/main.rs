#[cfg(target_os = "freebsd")]
mod freebsd;

#[cfg(target_os = "freebsd")]
fn main() {
    std::process::exit(freebsd::run());
}

#[cfg(not(target_os = "freebsd"))]
fn main() {
    eprintln!("mink-jail-exec is only supported on FreeBSD");
    std::process::exit(1);
}

//! Fixture only. A single operation per temporary attempt, with the receipt
//! itself as the external effect. No production leases or secrets are used.
use std::{env, fs, io, io::Write};

fn decide() -> io::Result<&'static str> {
    let mut args = env::args().skip(1);
    if args.next().as_deref() != Some("call_0") || fs::read_to_string("owner")? != "worker-1" {
        return Ok("denied");
    }
    let id = args.next().unwrap_or_default();
    if id.len() != 36
        || !id.bytes().enumerate().all(|(i, c)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                c == b'-'
            } else {
                c.is_ascii_hexdigit()
            }
        })
    {
        return Ok("denied");
    }
    match fs::File::create_new("effect") {
        Ok(mut file) => {
            file.write_all(id.as_bytes())?;
            file.sync_all()?;
            Ok("created")
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            if fs::read_to_string("effect")? == id {
                Ok("existing")
            } else {
                Ok("denied")
            }
        }
        Err(e) => Err(e),
    }
}

fn main() -> io::Result<()> {
    println!("{}", decide()?);
    Ok(())
}

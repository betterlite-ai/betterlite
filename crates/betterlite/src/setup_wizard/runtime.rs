use super::{Launcher, MasterKeySource};
use rand::{TryRng as _, rngs::SysRng};
use std::io;
#[cfg(unix)]
use std::os::unix::process::CommandExt as _;
use std::path::Path;
#[cfg(unix)]
use std::process;

mod calls;
mod ports;
pub mod probe;

pub struct SystemRandom;
impl MasterKeySource for SystemRandom {
    fn bytes(&self) -> io::Result<[u8; 32]> {
        let mut bytes = [0; 32];
        SysRng
            .try_fill_bytes(&mut bytes)
            .map_err(io::Error::other)?;
        Ok(bytes)
    }
}
pub struct ExecLauncher;
impl Launcher for ExecLauncher {
    fn exec(&self, program: &Path, args: &[String]) -> io::Error {
        #[cfg(unix)]
        {
            process::Command::new(program).args(args).exec()
        }
        #[cfg(not(unix))]
        {
            let _unused = (program, args);
            io::Error::from(io::ErrorKind::Unsupported)
        }
    }
}

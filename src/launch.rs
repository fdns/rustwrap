use crate::error::Error;
use crate::sandbox::PreparedLaunch;
use std::os::unix::process::CommandExt;

/// Replace this process with the prepared sandbox command.
///
/// On success this never returns. Only a failure to execute the prepared
/// program itself is reported here.
pub fn exec(launch: PreparedLaunch) -> Result<(), Error> {
    let mut command = launch.into_command();
    let program = command.get_program().to_os_string();
    let error = command.exec();
    Err(Error::Launch {
        program,
        source: error,
    })
}

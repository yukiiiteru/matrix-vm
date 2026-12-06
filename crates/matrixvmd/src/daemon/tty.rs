use std::{
    io::{self, BufReader},
    net::Shutdown,
    os::unix::net::UnixStream,
    thread,
    time::Instant,
};

use anyhow::{Result, anyhow};
use matrix_core::{
    http::{self, Request, Response},
    model::ExecTtyRequest,
    telemetry::milliseconds,
    vsock::GuestRequest,
};
use serde_json::json;

use super::{ApiError, ApiResult, Daemon, VM_RPC_TIMEOUT, body, validate_exec};

impl Daemon {
    pub fn exec_tty(
        &self,
        id: &str,
        request: &Request,
        mut client: BufReader<&UnixStream>,
    ) -> Result<()> {
        let client_socket = *client.get_ref();
        let vm = match self.vm(id) {
            Ok(vm) => vm,
            Err(error) => return write_error(client_socket, error),
        };
        let _exec = vm.exec_gate.read().unwrap();
        let record = vm.record();
        let started = Instant::now();
        let setup = (|| -> ApiResult<_> {
            let input: ExecTtyRequest = body(request)?;
            validate_exec(&record, &input.cmd, &input.env, input.workdir.as_deref())?;
            if input.cols == 0 || input.rows == 0 {
                return Err(ApiError::message(400, "TTY dimensions must be nonzero"));
            }
            let cmd = input.cmd;
            let guest = vm
                .guest()
                .open_tty(
                    &GuestRequest::ExecTty {
                        cmd: cmd.clone(),
                        env: input.env,
                        workdir: input.workdir,
                        cols: input.cols,
                        rows: input.rows,
                    },
                    VM_RPC_TIMEOUT,
                )
                .map_err(|error| ApiError::new(502, error))?;
            Ok((cmd, guest))
        })();
        let (cmd, mut guest) = match setup {
            Ok(setup) => setup,
            Err(error) => return write_error(client_socket, error),
        };

        let result = (|| {
            client_socket.set_read_timeout(None)?;
            http::accept_tty(client_socket)?;
            relay(&mut client, &mut guest)
        })();
        vm.audit(
            &record,
            "exec_tty_completed",
            json!({
                "cmd": cmd, "duration_ms": milliseconds(started.elapsed()),
                "error": result.as_ref().err().map(|error| format!("{error:#}")),
            }),
        );
        result
    }
}

fn write_error(client: &UnixStream, error: ApiError) -> Result<()> {
    http::write_response(
        client,
        &Response::error(error.status, &format!("{:#}", error.error)),
    )
}

fn relay(client: &mut BufReader<&UnixStream>, guest: &mut BufReader<UnixStream>) -> Result<()> {
    let client_socket = *client.get_ref();
    let guest_socket = guest.get_ref().try_clone()?;
    thread::scope(|scope| {
        let input = scope.spawn(|| {
            let result = io::copy(client, &mut &guest_socket);
            let _ = guest_socket.shutdown(Shutdown::Write);
            result
        });
        let output = io::copy(guest, &mut &*client_socket);
        // Guest EOF may come while the client is idle waiting for terminal input.
        let _ = client_socket.shutdown(Shutdown::Both);
        if output.is_err() {
            let _ = guest_socket.shutdown(Shutdown::Both);
        }
        let input = input
            .join()
            .map_err(|_| anyhow!("TTY relay worker panicked"))?;
        output?;
        input?;
        Ok(())
    })
}

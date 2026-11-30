use super::{check_cancel, rate::Rate};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::mem::size_of;
use std::path::Path;
use std::ptr::null_mut;
use std::sync::atomic::AtomicBool;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use tokio::runtime::{Builder, Runtime};
use windows::Win32::System::Com::CoCreateGuid;
use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;

pub(super) struct UploadPipe {
    path: String,
    server: NamedPipeServer,
    runtime: Runtime,
    source: File,
    rate: Rate,
}

impl UploadPipe {
    pub(super) fn new(source: &Path, offset: u64, rate: Rate) -> io::Result<Self> {
        let mut source = File::open(source)?;
        if offset > 0 {
            source.seek(SeekFrom::Start(offset))?;
        }
        // SAFETY: CoCreateGuid takes no arguments and needs no COM apartment.
        let id = unsafe { CoCreateGuid() }
            .map_err(io::Error::other)?
            .to_u128();
        let path = format!(r"\\.\pipe\arco-ftp-upload-{id:032x}");
        let runtime = Builder::new_current_thread().enable_all().build()?;
        let server = {
            let _entered = runtime.enter();
            // curl runs under the same Windows account. Other accounts cannot open the pipe.
            let sid = crate::administration::current_account_sid()?;
            let acl: Vec<_> = format!("D:P(A;;GA;;;{sid})")
                .encode_utf16()
                .chain([0])
                .collect();
            let mut descriptor = null_mut();
            // SAFETY: The SDDL is NUL-terminated and descriptor is a valid out pointer.
            if unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    acl.as_ptr(),
                    1,
                    &mut descriptor,
                    null_mut(),
                )
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
            let mut attributes = SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: descriptor,
                bInheritHandle: 0,
            };
            // SAFETY: The pipe creation reads the live attributes and copies the descriptor.
            let server = unsafe {
                ServerOptions::new()
                    .access_inbound(false)
                    .first_pipe_instance(true)
                    .reject_remote_clients(true)
                    .create_with_security_attributes_raw(
                        &path,
                        (&mut attributes as *mut SECURITY_ATTRIBUTES).cast(),
                    )
            };
            // SAFETY: The SDDL conversion allocated descriptor with LocalAlloc.
            unsafe { LocalFree(descriptor) };
            server?
        };
        Ok(Self {
            path,
            server,
            runtime,
            source,
            rate,
        })
    }

    pub(super) fn path(&self) -> &str {
        &self.path
    }

    pub(super) fn send(self, stop: &AtomicBool) -> io::Result<()> {
        let Self {
            mut server,
            runtime,
            mut source,
            mut rate,
            ..
        } = self;
        runtime.block_on(async {
            tokio::select! {
                result = async {
                    server.connect().await?;
                    let mut buffer = [0; 32 * 1024];
                    let mut sent = 0;
                    loop {
                        check_cancel(stop)?;
                        let capacity = rate.chunk(buffer.len());
                        let count = source.read(&mut buffer[..capacity])?;
                        if count == 0 {
                            return Ok(());
                        }
                        sent += count as u64;
                        rate.wait_async(sent, stop).await?;
                        server.write_all(&buffer[..count]).await?;
                    }
                } => result,
                result = wait_for_stop(stop) => result,
            }
        })
    }
}

async fn wait_for_stop(stop: &AtomicBool) -> io::Result<()> {
    loop {
        check_cancel(stop)?;
        tokio::time::sleep(Duration::from_millis(75)).await;
    }
}

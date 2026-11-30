use super::{HttpRequest, Security};
use crate::ftp::{AddressFamily, LIST_LIMIT, check_cancel, rate::Rate};
use curl::MultiError;
use curl::easy::{Auth, Easy2, Handler, IpResolve, List, ReadError, SeekResult, WriteError};
use curl::multi::Multi;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};
use tempfile::NamedTempFile;

const HEADER_LIMIT: usize = 256 * 1024;

pub(super) fn execute(
    request: &HttpRequest<'_>,
    source: &Path,
    headers: &NamedTempFile,
    rate: Rate,
    cancel: &AtomicBool,
    observe: &mut dyn FnMut(&NamedTempFile) -> io::Result<()>,
) -> io::Result<Vec<u8>> {
    check_cancel(cancel)?;
    let file = File::open(source)?;
    let size = file.metadata()?.len();
    let mut curl = Easy2::new(Upload {
        file,
        rate,
        size,
        offset: 0,
        produced: 0,
        pending: None,
        headers,
        header_size: 0,
        body: Vec::new(),
        failure: None,
        cancel,
        observe,
    });
    (|| -> Result<(), curl::Error> {
        curl.url(request.url.as_str())?;
        curl.upload(true)?;
        curl.custom_request(request.verb)?;
        curl.in_filesize(size)?;
        curl.progress(true)?;
        curl.connect_timeout(Duration::from_secs(15))?;
        curl.low_speed_time(Duration::from_secs(30))?;
        curl.low_speed_limit(1)?;
        if request.timeout {
            curl.timeout(Duration::from_secs(75))?;
        }
        let connection = &request.session.connection;
        if let Some(proxy) = &connection.proxy {
            curl.noproxy("")?;
            curl.proxy(proxy.as_str())?;
            if let Some((user, password)) = connection.proxy_credentials() {
                curl.proxy_username(user)?;
                curl.proxy_password(password)?;
            }
        } else {
            curl.noproxy("*")?;
            curl.proxy("")?;
        }
        curl.ip_resolve(match connection.options.family {
            AddressFamily::Automatic => IpResolve::Any,
            AddressFamily::Ipv4 => IpResolve::V4,
            AddressFamily::Ipv6 => IpResolve::V6,
        })?;
        if let Some(ca) = &connection.options.ca_bundle {
            curl.cainfo(ca)?;
        }
        let same_origin = request.url.origin() == connection.url.origin();
        if (same_origin || request.session.security() == Security::S3)
            && let Some(cert) = &connection.options.client_certificate
        {
            curl.ssl_cert(format!("CurrentUser\\MY\\{cert}"))?;
        }
        if request.session.security() == Security::S3 {
            curl.aws_sigv4(&format!("aws:amz:{}:s3", connection.s3_region))?;
            if let Some((user, secret)) = &request.credentials {
                curl.username(user)?;
                curl.password(secret)?;
            }
        } else if same_origin && connection.webdav_windows_auth {
            curl.http_auth(Auth::new().gssnegotiate(true))?;
            curl.username("")?;
            curl.password("")?;
        } else if same_origin && !connection.user.is_empty() {
            curl.http_auth(Auth::new().auto(true))?;
            curl.username(&connection.user)?;
            curl.password(&request.session.password)?;
        }
        let mut list = List::new();
        for header in &request.headers {
            list.append(header)?;
        }
        curl.http_headers(list)
    })()
    .map_err(transport_error)?;
    let multi = Multi::new();
    let mut handle = multi.add2(curl).map_err(multi_error)?;
    const INTERVAL: Duration = Duration::from_millis(75);
    loop {
        check_cancel(cancel)?;
        if handle.get_mut().delay() == Some(Duration::ZERO) {
            handle.get_mut().pending = None;
            handle.unpause_read().map_err(transport_error)?;
        }
        if multi.perform().map_err(multi_error)? == 0 {
            break;
        }
        let wait = handle.get_mut().delay().unwrap_or(INTERVAL);
        multi
            .poll(&mut [], wait.min(INTERVAL))
            .map_err(multi_error)?;
    }
    let mut result = None;
    multi.messages(|message| {
        if let Some(done) = message.result_for2(&handle) {
            result = Some(done);
        }
    });
    let upload = handle.get_mut();
    if let Some(error) = upload.failure.take() {
        return Err(error);
    }
    check_cancel(cancel)?;
    result
        .ok_or_else(|| io::Error::other("Der HTTP-Upload meldet kein Ergebnis."))?
        .map_err(transport_error)?;
    Ok(std::mem::take(&mut upload.body))
}

struct Upload<'a> {
    file: File,
    rate: Rate,
    size: u64,
    offset: u64,
    produced: u64,
    pending: Option<usize>,
    headers: &'a NamedTempFile,
    header_size: usize,
    body: Vec<u8>,
    failure: Option<io::Error>,
    cancel: &'a AtomicBool,
    observe: &'a mut dyn FnMut(&NamedTempFile) -> io::Result<()>,
}

impl Upload<'_> {
    fn capacity(&self, offered: usize) -> usize {
        let remaining = self.size.saturating_sub(self.offset);
        self.rate
            .chunk(offered)
            .min(remaining.try_into().unwrap_or(usize::MAX))
    }

    fn delay(&mut self) -> Option<Duration> {
        self.pending.map(|offered| {
            let until = self.produced + self.capacity(offered) as u64;
            self.rate.delay(until, Instant::now())
        })
    }
}

impl Handler for Upload<'_> {
    fn read(&mut self, data: &mut [u8]) -> Result<usize, ReadError> {
        let capacity = self.capacity(data.len());
        if capacity == 0 {
            self.pending = None;
            return Ok(0);
        }
        let until = self.produced + capacity as u64;
        if !self.rate.delay(until, Instant::now()).is_zero() {
            // The receive side stays active during throttling. Servers may
            // challenge authentication or reject a PUT before consuming it.
            self.pending = Some(data.len());
            return Err(ReadError::Pause);
        }
        self.pending = None;
        let result = (|| {
            check_cancel(self.cancel)?;
            let count = self.file.read(&mut data[..capacity])?;
            if count == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "Die HTTP-Uploadquelle wurde verkürzt.",
                ));
            }
            self.produced += count as u64;
            self.rate.record(self.produced);
            self.offset += count as u64;
            Ok(count)
        })();
        result.map_err(|error| {
            self.failure = Some(error);
            ReadError::Abort
        })
    }

    fn seek(&mut self, position: SeekFrom) -> SeekResult {
        match self.file.seek(position) {
            Ok(offset) => {
                self.offset = offset;
                SeekResult::Ok
            }
            Err(error) => {
                self.failure = Some(error);
                SeekResult::Fail
            }
        }
    }

    fn header(&mut self, data: &[u8]) -> bool {
        self.header_size += data.len();
        let result = if self.header_size <= HEADER_LIMIT {
            self.headers.as_file().write_all(data)
        } else {
            Err(io::Error::other(
                "Die HTTP-Antwort enthält zu viele Header.",
            ))
        };
        if let Err(error) = result {
            self.failure = Some(error);
            return false;
        }
        true
    }

    fn write(&mut self, data: &[u8]) -> Result<usize, WriteError> {
        if self.body.len() + data.len() > LIST_LIMIT {
            self.failure = Some(io::Error::other(
                "Die HTTP-Antwort überschreitet das Größenlimit.",
            ));
            return Ok(0);
        }
        self.body.extend_from_slice(data);
        Ok(data.len())
    }

    fn progress(&mut self, _: f64, _: f64, _: f64, _: f64) -> bool {
        if let Err(error) = check_cancel(self.cancel).and_then(|()| (self.observe)(self.headers)) {
            self.failure = Some(error);
            return false;
        }
        true
    }
}

fn multi_error(error: MultiError) -> io::Error {
    io::Error::other(format!(
        "HTTP-Upload fehlgeschlagen (libcurl Multi {}).",
        error.code()
    ))
}

fn transport_error(error: curl::Error) -> io::Error {
    let kind = match error.code() {
        7 => io::ErrorKind::ConnectionRefused,
        28 => io::ErrorKind::TimedOut,
        18 | 52 => io::ErrorKind::UnexpectedEof,
        51 | 58 | 60 | 77 | 90 | 91 => io::ErrorKind::PermissionDenied,
        55 | 56 => io::ErrorKind::ConnectionReset,
        _ => io::ErrorKind::Other,
    };
    io::Error::new(
        kind,
        format!("HTTP-Upload fehlgeschlagen (libcurl {}).", error.code()),
    )
}

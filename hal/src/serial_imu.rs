use anyhow::{bail, Result};
use doso_core::ImuState;

use crate::hipnuc::{decode_hi91_payload, ProtoframeStreamDecoder};

pub const DEFAULT_IMU_BAUD: u32 = 921_600;
pub const IMU_STALE_TIMEOUT_US: u64 = 300_000;

/// Parses and validates Hipnuc Hi91 UART baud rate (`115200`, `460800`, `921600`).
pub fn parse_imu_baud(raw: Option<&str>) -> Result<u32> {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(DEFAULT_IMU_BAUD);
    };
    let baud: u32 = trimmed
        .parse()
        .map_err(|_| anyhow::anyhow!("Invalid DOSO_IMU_BAUD '{trimmed}'"))?;
    match baud {
        115_200 | 460_800 | 921_600 => Ok(baud),
        other => bail!("Unsupported IMU baud rate {other}; expected 115200, 460800, or 921600"),
    }
}

/// Resolves IMU baud rate from `DOSO_IMU_BAUD`, defaulting to `921600`.
pub fn resolve_imu_baud_from_env() -> Result<u32> {
    let val = std::env::var("DOSO_IMU_BAUD").ok();
    parse_imu_baud(val.as_deref())
}

/// Cross-platform streaming Hipnuc Hi91 serial state buffer with 200ms staleness & disconnect gating.
#[derive(Default)]
pub struct ImuSerialState {
    decoder: ProtoframeStreamDecoder,
    latest: ImuState,
    connected: bool,
    frames_decoded: u64,
}

impl ImuSerialState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn frames_decoded(&self) -> u64 {
        self.frames_decoded
    }

    pub fn is_connected(&self) -> bool {
        self.connected
    }

    /// Marks serial link as disconnected; `sample()` rides through brief glitches
    /// until `IMU_STALE_TIMEOUT_US` elapses so a single USB hiccup does not trip motors.
    pub fn mark_disconnected(&mut self) {
        self.connected = false;
        self.decoder.clear();
    }

    pub fn mark_connected(&mut self) {
        self.connected = true;
        self.decoder.clear();
    }

    /// Streams an arbitrary serial byte chunk through `ProtoframeStreamDecoder` + `decode_hi91_payload`.
    /// Returns the number of valid Hi91 frames decoded in this chunk.
    pub fn push_chunk(&mut self, chunk: &[u8], now_us: u64) -> usize {
        let mut count = 0usize;
        let latest = &mut self.latest;
        let connected = &mut self.connected;
        let total = &mut self.frames_decoded;
        self.decoder.push_and_decode(chunk, |payload| {
            if let Ok(imu) = decode_hi91_payload(payload, now_us) {
                *latest = imu;
                *connected = true;
                *total += 1;
                count += 1;
            }
        });
        count
    }

    /// Samples the latest `ImuState` at `now_us`, marking `online = false` only if no valid frame
    /// has arrived or the last valid frame is older than `IMU_STALE_TIMEOUT_US` (`300_000 us`).
    pub fn sample(&mut self, now_us: u64) -> ImuState {
        if !self.latest.online
            || (now_us < self.latest.timestamp_us)
            || now_us.saturating_sub(self.latest.timestamp_us) > IMU_STALE_TIMEOUT_US
        {
            self.latest.online = false;
        }
        self.latest
    }
}

#[cfg(target_os = "linux")]
mod linux_reader {
    use std::ffi::CString;
    use std::os::unix::fs::MetadataExt;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    use anyhow::{bail, Result};
    use doso_core::ImuState;

    use crate::hipnuc::{decode_hi91_payload, ProtoframeStreamDecoder};

    use super::{parse_imu_baud, ImuSerialState, IMU_STALE_TIMEOUT_US};

    const IMU_SILENCE_REOPEN_TIMEOUT: Duration = Duration::from_millis(400);
    const IMU_INITIAL_OPEN_RETRIES: usize = 15;
    const IMU_INITIAL_OPEN_RETRY_MS: u64 = 200;

    fn fd_dev_ino(fd: i32) -> Option<(u64, u64)> {
        if fd < 0 {
            return None;
        }
        unsafe {
            let mut st: libc::stat = std::mem::zeroed();
            if libc::fstat(fd, &mut st) == 0 {
                #[allow(clippy::unnecessary_cast)]
                return Some((st.st_dev as u64, st.st_ino as u64));
            }
        }
        None
    }

    fn path_dev_ino(path: &str) -> Option<(u64, u64)> {
        std::fs::metadata(path).ok().map(|m| (m.dev(), m.ino()))
    }

    struct SharedImuSlot {
        state: ImuSerialState,
        last_rx_instant: Option<Instant>,
        last_rx_sample_ts_us: Option<(Instant, u64)>,
    }

    /// Non-blocking Linux `termios` background reader for Hipnuc Hi91 IMU (`/dev/imu` / `/dev/ttyUSB*`).
    pub struct SerialImuReader {
        shared: Arc<Mutex<SharedImuSlot>>,
        stop_flag: Arc<AtomicBool>,
        handle: Option<JoinHandle<()>>,
    }

    impl SerialImuReader {
        pub fn open(port_path: &str, baud: u32) -> Result<Self> {
            Self::open_with_retry(port_path, baud, true)
        }

        pub fn open_with_retry(
            port_path: &str,
            baud: u32,
            require_initial_open: bool,
        ) -> Result<Self> {
            let _ = parse_imu_baud(Some(&baud.to_string()))?;
            let (initial_fd, initially_connected) = {
                let attempts = if require_initial_open {
                    IMU_INITIAL_OPEN_RETRIES
                } else {
                    1
                };
                let mut opened = (-1, false);
                let mut last_err = None;
                for attempt in 0..attempts {
                    match Self::open_and_configure_tty(port_path, baud) {
                        Ok(fd) => {
                            opened = (fd, true);
                            last_err = None;
                            break;
                        }
                        Err(err) => {
                            last_err = Some(err);
                            if attempt + 1 < attempts {
                                thread::sleep(Duration::from_millis(IMU_INITIAL_OPEN_RETRY_MS));
                            }
                        }
                    }
                }
                if let Some(err) = last_err {
                    if require_initial_open {
                        return Err(err);
                    }
                }
                opened
            };
            let boot = Instant::now();
            let shared = Arc::new(Mutex::new(SharedImuSlot {
                state: {
                    let mut st = ImuSerialState::new();
                    if initially_connected {
                        st.mark_connected();
                    }
                    st
                },
                last_rx_instant: None,
                last_rx_sample_ts_us: None,
            }));
            let stop_flag = Arc::new(AtomicBool::new(false));
            let worker_shared = Arc::clone(&shared);
            let worker_stop = Arc::clone(&stop_flag);
            let port_owned = port_path.to_string();

            let handle = thread::Builder::new()
                .name("doso-imu-rx".into())
                .spawn(move || {
                    Self::reader_loop(
                        initial_fd,
                        &port_owned,
                        baud,
                        boot,
                        worker_shared,
                        worker_stop,
                    );
                })?;

            Ok(Self {
                shared,
                stop_flag,
                handle: Some(handle),
            })
        }

        /// Reads latest `ImuState` translated into the caller's `now_us` clock domain so there is
        /// zero clock skew regardless of when the caller's monotonic epoch started.
        ///
        /// Caches the translated `timestamp_us` per received frame (`rx_at`) so repeated calls
        /// without a new IMU packet return a bit-identical timestamp without scheduling jitter.
        pub fn sample(&self, now_us: u64) -> ImuState {
            let mut guard = self.shared.lock().unwrap_or_else(|p| p.into_inner());
            let Some(rx_at) = guard.last_rx_instant else {
                return ImuState {
                    online: false,
                    ..guard.state.latest
                };
            };
            let age_us = Instant::now().saturating_duration_since(rx_at).as_micros() as u64;
            let sample_ts = match guard.last_rx_sample_ts_us {
                Some((cached_rx, cached_ts)) if cached_rx == rx_at && cached_ts <= now_us => {
                    cached_ts
                }
                _ => {
                    let ts = now_us.saturating_sub(age_us);
                    guard.last_rx_sample_ts_us = Some((rx_at, ts));
                    ts
                }
            };
            let mut out = guard.state.latest;
            out.timestamp_us = sample_ts;
            if age_us > IMU_STALE_TIMEOUT_US {
                out.online = false;
            }
            out
        }

        fn open_and_configure_tty(port_path: &str, baud: u32) -> Result<i32> {
            let speed = match baud {
                115_200 => libc::B115200,
                460_800 => libc::B460800,
                921_600 => libc::B921600,
                other => bail!("Unsupported IMU baud rate {other}"),
            };
            let c_path = CString::new(port_path)
                .map_err(|_| anyhow::anyhow!("Invalid serial port path '{port_path}'"))?;
            unsafe {
                let fd = libc::open(
                    c_path.as_ptr(),
                    libc::O_RDWR | libc::O_NOCTTY | libc::O_NONBLOCK | libc::O_CLOEXEC,
                );
                if fd < 0 {
                    bail!(
                        "open({port_path}) failed: {}",
                        std::io::Error::last_os_error()
                    );
                }
                let mut tty: libc::termios = std::mem::zeroed();
                if libc::tcgetattr(fd, &mut tty) != 0 {
                    let err = std::io::Error::last_os_error();
                    libc::close(fd);
                    bail!("tcgetattr({port_path}) failed: {err}");
                }
                libc::cfmakeraw(&mut tty);
                if libc::cfsetispeed(&mut tty, speed) != 0
                    || libc::cfsetospeed(&mut tty, speed) != 0
                {
                    let err = std::io::Error::last_os_error();
                    libc::close(fd);
                    bail!("cfsetspeed({port_path}, {baud}) failed: {err}");
                }
                tty.c_cflag |= libc::CLOCAL | libc::CREAD | libc::CS8;
                tty.c_cflag &= !(libc::CSTOPB | libc::CRTSCTS);
                // With O_NONBLOCK, VMIN=1 ensures an empty TTY buffer returns EAGAIN instead of 0
                // (VMIN=0 causes Linux n_tty read() to return 0 on empty buffer, mimicking EOF).
                tty.c_cc[libc::VMIN] = 1;
                tty.c_cc[libc::VTIME] = 0;
                if libc::tcsetattr(fd, libc::TCSANOW, &tty) != 0 {
                    let err = std::io::Error::last_os_error();
                    libc::close(fd);
                    bail!("tcsetattr({port_path}) failed: {err}");
                }
                libc::tcflush(fd, libc::TCIFLUSH);
                Ok(fd)
            }
        }

        fn reader_loop(
            mut fd: i32,
            port_path: &str,
            baud: u32,
            boot: Instant,
            shared: Arc<Mutex<SharedImuSlot>>,
            stop: Arc<AtomicBool>,
        ) {
            let mut buf = [0u8; 1024];
            let mut decoder = ProtoframeStreamDecoder::default();
            let mut reopen_warned = false;
            let mut last_valid_or_open = Instant::now();
            let mut last_inode_check = Instant::now();
            while !stop.load(Ordering::Relaxed) {
                if fd < 0 {
                    thread::sleep(Duration::from_millis(200));
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    match Self::open_and_configure_tty(port_path, baud) {
                        Ok(new_fd) => {
                            fd = new_fd;
                            decoder.clear();
                            reopen_warned = false;
                            last_valid_or_open = Instant::now();
                            last_inode_check = Instant::now();
                            let mut guard = shared.lock().unwrap_or_else(|p| p.into_inner());
                            guard.state.mark_connected();
                        }
                        Err(err) => {
                            if !reopen_warned {
                                reopen_warned = true;
                                tracing::warn!(
                                    port = port_path,
                                    error = %err,
                                    "Serial IMU TTY open/reopen failed; retrying in background"
                                );
                            }
                        }
                    }
                    continue;
                }

                if last_inode_check.elapsed() >= Duration::from_millis(500) {
                    last_inode_check = Instant::now();
                    if let Some(cur_id) = fd_dev_ino(fd) {
                        if path_dev_ino(port_path) != Some(cur_id) {
                            tracing::warn!(
                                port = port_path,
                                "Serial IMU TTY device node changed or disappeared; reopening"
                            );
                            decoder.clear();
                            Self::disconnect_fd(&mut fd, &shared);
                            continue;
                        }
                    }
                }
                if last_valid_or_open.elapsed() >= IMU_SILENCE_REOPEN_TIMEOUT {
                    tracing::warn!(
                        port = port_path,
                        timeout_ms = IMU_SILENCE_REOPEN_TIMEOUT.as_millis() as u64,
                        "Serial IMU stream silent past watchdog; reopening TTY"
                    );
                    decoder.clear();
                    Self::disconnect_fd(&mut fd, &shared);
                    continue;
                }

                let mut pfd = libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                };
                let pr = unsafe { libc::poll(&mut pfd, 1, 5) };
                if pr < 0 {
                    let err = std::io::Error::last_os_error();
                    if err.raw_os_error() == Some(libc::EINTR) {
                        continue;
                    }
                    decoder.clear();
                    Self::disconnect_fd(&mut fd, &shared);
                    continue;
                }
                if pr == 0 {
                    continue;
                }
                if (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
                    decoder.clear();
                    Self::disconnect_fd(&mut fd, &shared);
                    continue;
                }
                if (pfd.revents & libc::POLLIN) == 0 {
                    continue;
                }

                loop {
                    let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
                    if n > 0 {
                        let now_inst = Instant::now();
                        let rel_us = now_inst.saturating_duration_since(boot).as_micros() as u64;
                        let mut decoded_count = 0usize;
                        let mut newest_imu: Option<ImuState> = None;
                        decoder.push_and_decode(&buf[..n as usize], |payload| {
                            if let Ok(imu) = decode_hi91_payload(payload, rel_us) {
                                newest_imu = Some(imu);
                                decoded_count += 1;
                            }
                        });
                        if let Some(imu) = newest_imu {
                            last_valid_or_open = now_inst;
                            let mut guard = shared.lock().unwrap_or_else(|p| p.into_inner());
                            guard.state.latest = imu;
                            guard.state.connected = true;
                            guard.state.frames_decoded += decoded_count as u64;
                            guard.last_rx_instant = Some(now_inst);
                            guard.last_rx_sample_ts_us = None;
                        }
                    } else if n == 0 {
                        decoder.clear();
                        Self::disconnect_fd(&mut fd, &shared);
                        break;
                    } else {
                        let errno = std::io::Error::last_os_error().raw_os_error();
                        if errno == Some(libc::EAGAIN)
                            || errno == Some(libc::EWOULDBLOCK)
                            || errno == Some(libc::EINTR)
                        {
                            break;
                        }
                        decoder.clear();
                        Self::disconnect_fd(&mut fd, &shared);
                        break;
                    }
                }
            }
            if fd >= 0 {
                unsafe {
                    libc::close(fd);
                }
            }
        }

        fn disconnect_fd(fd: &mut i32, shared: &Arc<Mutex<SharedImuSlot>>) {
            if *fd >= 0 {
                unsafe {
                    libc::close(*fd);
                }
                *fd = -1;
            }
            let mut guard = shared.lock().unwrap_or_else(|p| p.into_inner());
            guard.state.mark_disconnected();
        }
    }

    impl Drop for SerialImuReader {
        fn drop(&mut self) {
            self.stop_flag.store(true, Ordering::Relaxed);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::ffi::CStr;

        fn open_pty_pair() -> (i32, String) {
            unsafe {
                let master = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
                assert!(master >= 0, "posix_openpt failed");
                assert_eq!(libc::grantpt(master), 0, "grantpt failed");
                assert_eq!(libc::unlockpt(master), 0, "unlockpt failed");
                let mut name_buf = [0 as libc::c_char; 128];
                assert_eq!(
                    libc::ptsname_r(master, name_buf.as_mut_ptr(), name_buf.len()),
                    0,
                    "ptsname_r failed"
                );
                let slave_path = CStr::from_ptr(name_buf.as_ptr())
                    .to_string_lossy()
                    .into_owned();
                (master, slave_path)
            }
        }

        #[test]
        fn tty_vmin1_returns_eagain_on_empty_and_reader_stays_online_across_frames() {
            // 1. Verify open_and_configure_tty sets VMIN=1, VTIME=0 and empty read() returns EAGAIN (not 0/EOF)
            let (master1, slave_path1) = open_pty_pair();
            let fd = SerialImuReader::open_and_configure_tty(&slave_path1, 921_600).unwrap();
            unsafe {
                let mut tty: libc::termios = std::mem::zeroed();
                assert_eq!(libc::tcgetattr(fd, &mut tty), 0);
                assert_eq!(tty.c_cc[libc::VMIN], 1);
                assert_eq!(tty.c_cc[libc::VTIME], 0);

                let mut buf = [0u8; 64];
                let n = libc::read(fd, buf.as_mut_ptr().cast(), buf.len());
                assert_eq!(n, -1, "empty O_NONBLOCK+VMIN=1 tty must not return 0 (EOF)");
                let errno = std::io::Error::last_os_error().raw_os_error();
                assert!(
                    errno == Some(libc::EAGAIN) || errno == Some(libc::EWOULDBLOCK),
                    "expected EAGAIN/EWOULDBLOCK, got {errno:?}"
                );
                libc::close(fd);
                libc::close(master1);
            }

            // 2. Verify SerialImuReader decodes Hi91 frames over PTY and stays online without EOF disconnect loop
            let (master2, slave_path2) = open_pty_pair();
            let reader = SerialImuReader::open(&slave_path2, 921_600).unwrap();
            let hex = "5aa54c0002b39101002080e6c54740e20100cdcc4c3d0ad7a3bca4707d3f000020410000a0c10000b04000000000000000000000000000000000000000000000000055cf7d3fa9a8053e0000000000000000";
            let wire: Vec<u8> = (0..hex.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
                .collect();

            let t0 = Instant::now();
            for _ in 0..2 {
                let written = unsafe { libc::write(master2, wire.as_ptr().cast(), wire.len()) };
                assert_eq!(written, wire.len() as isize);

                let wait_start = Instant::now();
                let mut online = false;
                while wait_start.elapsed() < Duration::from_millis(120) {
                    if reader.sample(t0.elapsed().as_micros().max(1) as u64).online {
                        online = true;
                        break;
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                assert!(
                    online,
                    "SerialImuReader must stay connected and online after draining PTY frame"
                );
                thread::sleep(Duration::from_millis(30));
                let s1 = reader.sample(t0.elapsed().as_micros().max(1) as u64);
                assert!(
                    s1.online,
                    "SerialImuReader must remain online while idle (<200ms) instead of EOF disconnecting"
                );
                thread::sleep(Duration::from_millis(10));
                let s2 = reader.sample(t0.elapsed().as_micros().max(1) as u64);
                assert_eq!(
                    s1.timestamp_us, s2.timestamp_us,
                    "Repeated sample() without a new IMU frame must return a jitter-free identical timestamp_us"
                );
            }

            drop(reader);
            unsafe {
                libc::close(master2);
            }
        }
    }
}

#[cfg(target_os = "linux")]
pub use linux_reader::SerialImuReader;

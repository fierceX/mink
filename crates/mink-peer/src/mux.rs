use crate::transport::BoxedIo;
use anyhow::{Result, bail};
use bytes::{BufMut, Bytes, BytesMut};
use std::collections::{HashMap, VecDeque};
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::sync::{mpsc, watch};

const KIND_OPEN: u8 = 1;
const KIND_DATA: u8 = 2;
const KIND_WINDOW: u8 = 3;
const KIND_FIN: u8 = 4;
const KIND_RST: u8 = 5;
const KIND_PING: u8 = 6;
const KIND_PONG: u8 = 7;
const KIND_GOAWAY: u8 = 8;

const MAX_CHUNK: usize = 16 * 1024;
const INITIAL_WINDOW: u32 = 256 * 1024;
const REPLENISH_THRESHOLD: u32 = 128 * 1024;
const MAX_STREAMS: usize = 256;
const DATA_QUEUE_CAP: usize = 128;

#[derive(Debug, Clone, Copy)]
enum CtrlFrame {
    Open(u32),
    Window(u32, u32),
    Rst(u32),
    Ping(u32),
    Pong(u32),
    GoAway,
}

enum DataFrame {
    Chunk(u32, Bytes),
    Fin(u32),
}

impl CtrlFrame {
    fn encode(self, out: &mut [u8; 9]) {
        let (kind, id, arg) = match self {
            Self::Open(id) => (KIND_OPEN, id, 0),
            Self::Window(id, credit) => (KIND_WINDOW, id, credit),
            Self::Rst(id) => (KIND_RST, id, 0),
            Self::Ping(seq) => (KIND_PING, 0, seq),
            Self::Pong(seq) => (KIND_PONG, 0, seq),
            Self::GoAway => (KIND_GOAWAY, 0, 0),
        };
        out[0] = kind;
        out[1..5].copy_from_slice(&id.to_be_bytes());
        out[5..9].copy_from_slice(&arg.to_be_bytes());
    }
}

struct StreamState {
    rx_buf: VecDeque<u8>,
    rx_fin: bool,
    rx_rst: bool,
    rx_waker: Option<Waker>,
    unacked: u32,
    tx_window: u32,
    tx_fin: bool,
    tx_rst: bool,
    tx_waker: Option<Waker>,
}

impl StreamState {
    fn new() -> Self {
        Self {
            rx_buf: VecDeque::new(),
            rx_fin: false,
            rx_rst: false,
            rx_waker: None,
            unacked: 0,
            tx_window: INITIAL_WINDOW,
            tx_fin: false,
            tx_rst: false,
            tx_waker: None,
        }
    }
}

struct Shared {
    streams: Mutex<HashMap<u32, Arc<Mutex<StreamState>>>>,
    closed: AtomicBool,
    next_id: AtomicU32,
    is_client: bool,
    ctrl_tx: mpsc::UnboundedSender<CtrlFrame>,
    data_tx: mpsc::Sender<DataFrame>,
    data_waiters: Mutex<Vec<Waker>>,
    start: Instant,
    last_rx_ms: AtomicU64,
    close_tx: watch::Sender<bool>,
}

impl Shared {
    fn notify_all_closed(&self) {
        self.closed.store(true, Ordering::Release);
        let _ = self.close_tx.send(true);
        let entries: Vec<_> = {
            let mut map = self.streams.lock().unwrap_or_else(|e| e.into_inner());
            map.drain().map(|(_, s)| s).collect()
        };
        for entry in entries {
            let mut st = entry.lock().unwrap_or_else(|e| e.into_inner());
            if !st.rx_fin {
                st.rx_rst = true;
            }
            st.tx_rst = true;
            if let Some(w) = st.rx_waker.take() {
                w.wake();
            }
            if let Some(w) = st.tx_waker.take() {
                w.wake();
            }
        }
        let waiters = {
            let mut g = self.data_waiters.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *g)
        };
        for w in waiters {
            w.wake();
        }
    }

    fn maybe_gc(&self, id: u32, st: &StreamState) {
        if (st.rx_fin || st.rx_rst) && (st.tx_fin || st.tx_rst) {
            self.streams
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
        }
    }
}

#[derive(Clone)]
pub struct MuxHandle {
    shared: Arc<Shared>,
}

impl MuxHandle {
    pub fn open_stream(&self) -> Result<MuxStream> {
        if self.is_closed() {
            bail!("mux session closed");
        }
        let mut streams = self
            .shared
            .streams
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if self.is_closed() {
            bail!("mux session closed");
        }
        if streams.len() >= MAX_STREAMS {
            bail!("mux stream limit reached");
        }
        let id = self.shared.next_id.fetch_add(2, Ordering::Relaxed);
        let state = Arc::new(Mutex::new(StreamState::new()));
        streams.insert(id, state.clone());
        drop(streams);
        if self.shared.ctrl_tx.send(CtrlFrame::Open(id)).is_err() {
            self.shared
                .streams
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
            bail!("mux session closed");
        }
        Ok(MuxStream {
            id,
            state,
            shared: self.shared.clone(),
            dropped: false,
        })
    }

    pub fn is_closed(&self) -> bool {
        self.shared.closed.load(Ordering::Acquire)
    }

    pub fn active_stream_count(&self) -> usize {
        self.shared
            .streams
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    pub fn close(&self) {
        if !self.shared.closed.swap(true, Ordering::AcqRel) {
            let _ = self.shared.ctrl_tx.send(CtrlFrame::GoAway);
            self.shared.notify_all_closed();
        }
    }
}

pub struct MuxSession;

impl MuxSession {
    #[allow(clippy::new_ret_no_self)]
    pub fn new(io: BoxedIo, is_client: bool) -> (MuxHandle, mpsc::Receiver<MuxStream>) {
        Self::new_with_timeouts(
            io,
            is_client,
            Duration::from_secs(25),
            Duration::from_secs(70),
            Duration::from_secs(90),
        )
    }

    pub fn new_with_timeouts(
        io: BoxedIo,
        is_client: bool,
        ping_interval: Duration,
        dead_timeout: Duration,
        idle_close_timeout: Duration,
    ) -> (MuxHandle, mpsc::Receiver<MuxStream>) {
        let (ctrl_tx, ctrl_rx) = mpsc::unbounded_channel();
        let (data_tx, data_rx) = mpsc::channel(DATA_QUEUE_CAP);
        let (accept_tx, accept_rx) = mpsc::channel(64);
        let (close_tx, close_rx) = watch::channel(false);
        let shared = Arc::new(Shared {
            streams: Mutex::new(HashMap::new()),
            closed: AtomicBool::new(false),
            next_id: AtomicU32::new(if is_client { 1 } else { 2 }),
            is_client,
            ctrl_tx,
            data_tx,
            data_waiters: Mutex::new(Vec::new()),
            start: Instant::now(),
            last_rx_ms: AtomicU64::new(0),
            close_tx,
        });
        let (reader, writer) = tokio::io::split(io);
        tokio::spawn(writer_loop(
            writer,
            ctrl_rx,
            data_rx,
            shared.clone(),
            ping_interval,
            dead_timeout,
            idle_close_timeout,
        ));
        tokio::spawn(reader_loop(reader, accept_tx, close_rx, shared.clone()));
        (MuxHandle { shared }, accept_rx)
    }
}

async fn writer_loop<W: AsyncWrite + Unpin>(
    mut writer: W,
    mut ctrl_rx: mpsc::UnboundedReceiver<CtrlFrame>,
    mut data_rx: mpsc::Receiver<DataFrame>,
    shared: Arc<Shared>,
    ping_interval: Duration,
    dead_timeout: Duration,
    idle_close_timeout: Duration,
) {
    let mut header = [0u8; 9];
    let mut frame_buf = BytesMut::with_capacity(9 + MAX_CHUNK);
    let mut ping_tick = tokio::time::interval(ping_interval);
    ping_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ping_tick.tick().await;
    let mut ping_seq: u32 = 1;
    let mut idle_since: Option<Instant> = None;

    loop {
        tokio::select! {
            biased;
            ctrl = ctrl_rx.recv() => {
                let Some(frame) = ctrl else { break };
                frame.encode(&mut header);
                if writer.write_all(&header).await.is_err() {
                    break;
                }
                if matches!(frame, CtrlFrame::GoAway) {
                    let _ = writer.flush().await;
                    break;
                }
            }
            data = data_rx.recv() => {
                let Some(frame) = data else { break };
                let waiters = {
                    let mut g = shared.data_waiters.lock().unwrap_or_else(|e| e.into_inner());
                    std::mem::take(&mut *g)
                };
                for w in waiters {
                    w.wake();
                }
                match frame {
                    DataFrame::Chunk(stream_id, chunk) => {
                        frame_buf.clear();
                        frame_buf.put_u8(KIND_DATA);
                        frame_buf.put_u32(stream_id);
                        frame_buf.put_u32(chunk.len() as u32);
                        frame_buf.extend_from_slice(&chunk);
                        if writer.write_all(&frame_buf).await.is_err() {
                            break;
                        }
                    }
                    DataFrame::Fin(stream_id) => {
                        header[0] = KIND_FIN;
                        header[1..5].copy_from_slice(&stream_id.to_be_bytes());
                        header[5..9].copy_from_slice(&0u32.to_be_bytes());
                        if writer.write_all(&header).await.is_err() {
                            break;
                        }
                    }
                }
            }
            _ = ping_tick.tick() => {
                let now_ms = shared.start.elapsed().as_millis() as u64;
                let last_rx = shared.last_rx_ms.load(Ordering::Relaxed);
                if now_ms.saturating_sub(last_rx) >= dead_timeout.as_millis() as u64 {
                    break;
                }
                let is_idle = shared
                    .streams
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_empty();
                if is_idle {
                    let since = *idle_since.get_or_insert_with(Instant::now);
                    if since.elapsed() >= idle_close_timeout {
                        CtrlFrame::GoAway.encode(&mut header);
                        let _ = writer.write_all(&header).await;
                        let _ = writer.flush().await;
                        break;
                    }
                } else {
                    idle_since = None;
                }
                CtrlFrame::Ping(ping_seq).encode(&mut header);
                ping_seq = ping_seq.wrapping_add(1).max(1);
                if writer.write_all(&header).await.is_err() {
                    break;
                }
                let _ = writer.flush().await;
            }
        }
        if ctrl_rx.is_empty() && data_rx.is_empty() {
            let _ = writer.flush().await;
        }
    }
    let _ = writer.shutdown().await;
    shared.notify_all_closed();
}

async fn reader_loop<R: AsyncRead + Unpin>(
    mut reader: R,
    accept_tx: mpsc::Sender<MuxStream>,
    mut close_rx: watch::Receiver<bool>,
    shared: Arc<Shared>,
) {
    let mut header = [0u8; 9];
    let mut scratch = vec![0u8; MAX_CHUNK];
    loop {
        if *close_rx.borrow() {
            break;
        }
        tokio::select! {
            biased;
            res = close_rx.changed() => {
                if res.is_err() || *close_rx.borrow() {
                    break;
                }
                continue;
            }
            r = reader.read_exact(&mut header) => {
                if r.is_err() {
                    break;
                }
            }
        }
        let kind = header[0];
        let stream_id = u32::from_be_bytes([header[1], header[2], header[3], header[4]]);
        let arg = u32::from_be_bytes([header[5], header[6], header[7], header[8]]);
        if kind != KIND_DATA {
            shared
                .last_rx_ms
                .store(shared.start.elapsed().as_millis() as u64, Ordering::Relaxed);
        }

        match kind {
            KIND_OPEN => {
                let expected_remote_odd = !shared.is_client;
                if stream_id == 0 || (stream_id % 2 == 1) != expected_remote_odd {
                    let _ = shared.ctrl_tx.send(CtrlFrame::Rst(stream_id));
                    continue;
                }
                let entry = {
                    let mut map = shared.streams.lock().unwrap_or_else(|e| e.into_inner());
                    if map.contains_key(&stream_id) || map.len() >= MAX_STREAMS {
                        None
                    } else {
                        let st = Arc::new(Mutex::new(StreamState::new()));
                        map.insert(stream_id, st.clone());
                        Some(st)
                    }
                };
                let Some(state) = entry else {
                    let _ = shared.ctrl_tx.send(CtrlFrame::Rst(stream_id));
                    continue;
                };
                let stream = MuxStream {
                    id: stream_id,
                    state,
                    shared: shared.clone(),
                    dropped: false,
                };
                if accept_tx.send(stream).await.is_err() {
                    break;
                }
            }
            KIND_DATA => {
                let len = arg as usize;
                if len > MAX_CHUNK {
                    break;
                }
                if len > 0 && reader.read_exact(&mut scratch[..len]).await.is_err() {
                    break;
                }
                shared
                    .last_rx_ms
                    .store(shared.start.elapsed().as_millis() as u64, Ordering::Relaxed);
                let entry = shared
                    .streams
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&stream_id)
                    .cloned();
                if let Some(entry) = entry {
                    let mut overflow = false;
                    let waker = {
                        let mut st = entry.lock().unwrap_or_else(|e| e.into_inner());
                        if st.rx_fin || st.rx_rst || st.rx_buf.len() + len > INITIAL_WINDOW as usize
                        {
                            overflow = true;
                            st.rx_rst = true;
                            st.tx_rst = true;
                            st.rx_waker.take()
                        } else {
                            st.rx_buf.extend(&scratch[..len]);
                            st.rx_waker.take()
                        }
                    };
                    if let Some(w) = waker {
                        w.wake();
                    }
                    if overflow {
                        shared
                            .streams
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .remove(&stream_id);
                        let _ = shared.ctrl_tx.send(CtrlFrame::Rst(stream_id));
                    }
                }
            }
            KIND_WINDOW => {
                let entry = shared
                    .streams
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&stream_id)
                    .cloned();
                if let Some(entry) = entry {
                    let waker = {
                        let mut st = entry.lock().unwrap_or_else(|e| e.into_inner());
                        st.tx_window = st.tx_window.saturating_add(arg).min(INITIAL_WINDOW * 2);
                        st.tx_waker.take()
                    };
                    if let Some(w) = waker {
                        w.wake();
                    }
                }
            }
            KIND_FIN => {
                let entry = shared
                    .streams
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&stream_id)
                    .cloned();
                if let Some(entry) = entry {
                    let waker = {
                        let mut st = entry.lock().unwrap_or_else(|e| e.into_inner());
                        st.rx_fin = true;
                        shared.maybe_gc(stream_id, &st);
                        st.rx_waker.take()
                    };
                    if let Some(w) = waker {
                        w.wake();
                    }
                }
            }
            KIND_RST => {
                let entry = shared
                    .streams
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&stream_id);
                if let Some(entry) = entry {
                    let (rw, tw) = {
                        let mut st = entry.lock().unwrap_or_else(|e| e.into_inner());
                        st.rx_rst = true;
                        st.tx_rst = true;
                        (st.rx_waker.take(), st.tx_waker.take())
                    };
                    if let Some(w) = rw {
                        w.wake();
                    }
                    if let Some(w) = tw {
                        w.wake();
                    }
                }
            }
            KIND_PING => {
                let _ = shared.ctrl_tx.send(CtrlFrame::Pong(arg));
            }
            KIND_PONG => {}
            KIND_GOAWAY => {
                break;
            }
            _ => break,
        }
    }
    shared.notify_all_closed();
}

pub struct MuxStream {
    id: u32,
    state: Arc<Mutex<StreamState>>,
    shared: Arc<Shared>,
    dropped: bool,
}

impl AsyncRead for MuxStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !st.rx_buf.is_empty() {
            let want = buf.remaining().min(st.rx_buf.len());
            let (a, b) = st.rx_buf.as_slices();
            let first = want.min(a.len());
            buf.put_slice(&a[..first]);
            if first < want {
                buf.put_slice(&b[..want - first]);
            }
            st.rx_buf.drain(..want);
            st.unacked += want as u32;
            if st.unacked >= REPLENISH_THRESHOLD && !st.rx_fin && !st.rx_rst {
                let credit = st.unacked;
                if self
                    .shared
                    .ctrl_tx
                    .send(CtrlFrame::Window(self.id, credit))
                    .is_ok()
                {
                    st.unacked = 0;
                }
            }
            return Poll::Ready(Ok(()));
        }
        if st.rx_fin {
            return Poll::Ready(Ok(()));
        }
        if st.rx_rst || self.shared.closed.load(Ordering::Acquire) {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::ConnectionReset,
                "mux stream reset",
            )));
        }
        st.rx_waker = Some(cx.waker().clone());
        Poll::Pending
    }
}

impl AsyncWrite for MuxStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if self.shared.closed.load(Ordering::Acquire) {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "mux session closed",
            )));
        }
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.tx_fin || st.tx_rst {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "mux stream closed",
            )));
        }
        if st.tx_window == 0 {
            st.tx_waker = Some(cx.waker().clone());
            return Poll::Pending;
        }
        let n = buf.len().min(MAX_CHUNK).min(st.tx_window as usize);
        let chunk = Bytes::copy_from_slice(&buf[..n]);
        let mut waiters = self
            .shared
            .data_waiters
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match self
            .shared
            .data_tx
            .try_send(DataFrame::Chunk(self.id, chunk))
        {
            Ok(()) => {
                st.tx_window -= n as u32;
                Poll::Ready(Ok(n))
            }
            Err(mpsc::error::TrySendError::Full(_)) => {
                waiters.push(cx.waker().clone());
                Poll::Pending
            }
            Err(mpsc::error::TrySendError::Closed(_)) => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "mux session closed",
            ))),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !st.tx_fin && !st.tx_rst {
            let mut waiters = self
                .shared
                .data_waiters
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            match self.shared.data_tx.try_send(DataFrame::Fin(self.id)) {
                Ok(()) => {
                    st.tx_fin = true;
                    self.shared.maybe_gc(self.id, &st);
                }
                Err(mpsc::error::TrySendError::Full(_)) => {
                    waiters.push(cx.waker().clone());
                    return Poll::Pending;
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    st.tx_rst = true;
                }
            }
        }
        Poll::Ready(Ok(()))
    }
}

impl Drop for MuxStream {
    fn drop(&mut self) {
        if self.dropped {
            return;
        }
        self.dropped = true;
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !st.tx_fin && !st.tx_rst {
            st.tx_rst = true;
            st.rx_rst = true;
            let _ = self.shared.ctrl_tx.send(CtrlFrame::Rst(self.id));
            self.shared
                .streams
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&self.id);
        } else {
            self.shared.maybe_gc(self.id, &st);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn pair() -> (
        (MuxHandle, mpsc::Receiver<MuxStream>),
        (MuxHandle, mpsc::Receiver<MuxStream>),
    ) {
        let (a_io, b_io) = tokio::io::duplex(64 * 1024);
        (
            MuxSession::new(Box::new(a_io), true),
            MuxSession::new(Box::new(b_io), false),
        )
    }

    #[tokio::test]
    async fn concurrent_streams_and_large_flow_controlled_transfer() -> Result<()> {
        let ((client, _), (_server, mut server_rx)) = pair();
        let server_task = tokio::spawn(async move {
            while let Some(mut s) = server_rx.recv().await {
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let _ = s.read_to_end(&mut buf).await;
                    let _ = s.write_all(&buf).await;
                    let _ = s.shutdown().await;
                });
            }
        });

        // 10 concurrent streams each transferring > 256 KiB window (512 KiB).
        let payload = vec![0xABu8; 512 * 1024];
        let mut handles = Vec::new();
        for idx in 0..10 {
            let client = client.clone();
            let mut data = payload.clone();
            data[0] = idx as u8;
            handles.push(tokio::spawn(async move {
                let mut stream = client.open_stream()?;
                let (mut r, mut w) = tokio::io::split(&mut stream);
                let write_fut = async {
                    w.write_all(&data).await?;
                    w.shutdown().await?;
                    Ok::<_, io::Error>(())
                };
                let mut out = Vec::new();
                let read_fut = r.read_to_end(&mut out);
                let (wr, rd) = tokio::join!(write_fut, read_fut);
                wr?;
                rd?;
                assert_eq!(out.len(), data.len());
                assert_eq!(out, data);
                Ok::<_, anyhow::Error>(())
            }));
        }
        for h in handles {
            h.await??;
        }
        client.close();
        server_task.abort();
        Ok(())
    }

    #[tokio::test]
    async fn control_stream_is_not_blocked_by_saturated_bulk_stream() -> Result<()> {
        let ((client, _), (_server, mut server_rx)) = pair();
        let (bulk_started_tx, bulk_started_rx) = tokio::sync::oneshot::channel::<()>();
        let server_task = tokio::spawn(async move {
            let mut bulk_started_tx = Some(bulk_started_tx);
            while let Some(mut s) = server_rx.recv().await {
                let notify = bulk_started_tx.take();
                tokio::spawn(async move {
                    let mut first = [0u8; 4];
                    if s.read_exact(&mut first).await.is_err() {
                        return;
                    }
                    if &first == b"CTRL" {
                        let _ = s.write_all(b"OK").await;
                        let _ = s.shutdown().await;
                    } else {
                        if let Some(tx) = notify {
                            let _ = tx.send(());
                        }
                        // Slowly drain bulk stream.
                        let mut buf = [0u8; 1024];
                        while matches!(s.read(&mut buf).await, Ok(n) if n > 0) {
                            tokio::time::sleep(Duration::from_millis(2)).await;
                        }
                    }
                });
            }
        });

        let mut bulk = client.open_stream()?;
        bulk.write_all(b"BULK").await?;
        bulk_started_rx.await?;
        let bulk_writer = tokio::spawn(async move {
            let big = vec![0x55u8; 1024 * 1024];
            let _ = bulk.write_all(&big).await;
        });

        let mut ctrl = client.open_stream()?;
        ctrl.write_all(b"CTRL").await?;
        ctrl.shutdown().await?;
        let mut reply = [0u8; 2];
        tokio::time::timeout(Duration::from_secs(2), ctrl.read_exact(&mut reply)).await??;
        assert_eq!(&reply, b"OK");

        bulk_writer.abort();
        client.close();
        server_task.abort();
        Ok(())
    }

    #[tokio::test]
    async fn rst_on_drop_and_session_close_wake_blocked_streams() -> Result<()> {
        let ((client, _), (server, mut server_rx)) = pair();
        let mut s_client = client.open_stream()?;
        let mut s_server = server_rx.recv().await.unwrap();

        s_client.write_all(b"hello").await?;
        let mut buf = [0u8; 5];
        s_server.read_exact(&mut buf).await?;
        assert_eq!(&buf, b"hello");

        // Dropping client stream without shutdown sends RST.
        drop(s_client);
        let mut extra = [0u8; 16];
        let err = tokio::time::timeout(Duration::from_secs(2), s_server.read(&mut extra))
            .await?
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::ConnectionReset);

        // Session close tears down open streams cleanly.
        let mut s2 = client.open_stream()?;
        let mut s2_srv = server_rx.recv().await.unwrap();
        server.close();
        assert!(
            tokio::time::timeout(Duration::from_secs(2), s2.read(&mut extra))
                .await?
                .is_err()
        );
        assert!(s2_srv.write_all(b"x").await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn keepalive_keeps_active_stream_alive_and_idle_session_closes_cleanly() -> Result<()> {
        let (a_io, b_io) = tokio::io::duplex(64 * 1024);
        let (client, _) = MuxSession::new_with_timeouts(
            Box::new(a_io),
            true,
            Duration::from_millis(30),
            Duration::from_millis(100),
            Duration::from_millis(160),
        );
        let (_server, mut server_rx) = MuxSession::new_with_timeouts(
            Box::new(b_io),
            false,
            Duration::from_millis(30),
            Duration::from_millis(100),
            Duration::from_millis(160),
        );
        let server_task = tokio::spawn(async move {
            while let Some(mut s) = server_rx.recv().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 4];
                    if s.read_exact(&mut buf).await.is_ok() {
                        let _ = s.write_all(&buf).await;
                        let _ = s.shutdown().await;
                    }
                });
            }
        });

        let mut s = client.open_stream()?;
        // Hold stream open & silent past dead_timeout (100ms) and idle_close_timeout (160ms).
        tokio::time::sleep(Duration::from_millis(180)).await;
        assert!(!client.is_closed());
        s.write_all(b"ping").await?;
        let mut resp = [0u8; 4];
        s.read_exact(&mut resp).await?;
        assert_eq!(&resp, b"ping");
        s.shutdown().await?;
        drop(s);

        // Once all streams finish, the idle session should self-close after idle_close_timeout.
        tokio::time::timeout(Duration::from_secs(1), async {
            while !client.is_closed() {
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await?;
        server_task.abort();
        Ok(())
    }

    #[tokio::test]
    async fn dead_peer_is_detected_by_missing_pong() -> Result<()> {
        let (a_io, _b_io_unpolled) = tokio::io::duplex(8 * 1024);
        let (client, _) = MuxSession::new_with_timeouts(
            Box::new(a_io),
            true,
            Duration::from_millis(25),
            Duration::from_millis(80),
            Duration::from_secs(60),
        );
        tokio::time::timeout(Duration::from_millis(500), async {
            while !client.is_closed() {
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await?;
        Ok(())
    }
}

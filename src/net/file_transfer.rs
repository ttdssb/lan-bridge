use crate::net::protocol::{
    generate_unique_id, now_unix_ms, read_frame, read_frame_header, read_frame_payload,
    read_tcp_magic, sanitize_display_text, sanitize_rel_path, unique_destination_path, write_frame,
    write_json_frame, write_tcp_magic, ErrorMessage, FileHeaderMessage, OfferFileEntry,
    TextClipMessage, TransferOffer, FILE_CHUNK_SIZE, MAX_CHUNK_FRAME_BYTES,
    MAX_CONTROL_FRAME_BYTES, MAX_FILE_HEADER_FRAME_BYTES, MAX_OFFER_FRAME_BYTES,
    MAX_TEXT_CLIP_FRAME_BYTES, MSG_ACCEPT, MSG_CANCEL, MSG_ERROR, MSG_FILE_CHUNK, MSG_FILE_HEADER,
    MSG_OFFER, MSG_REJECT, MSG_TEXT_CLIP, MSG_TRANSFER_DONE,
};
use crossbeam_channel::{bounded, RecvTimeoutError, Sender};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const IO_TIMEOUT: Duration = Duration::from_secs(30);
const APPROVAL_WAIT_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_TRANSFER_HISTORY: usize = 100;
const MAX_CLIP_HISTORY: usize = 100;
const MAX_OFFER_FILE_COUNT: usize = 100_000;
const MAX_CONCURRENT_CONNECTIONS: usize = 8;
const MAX_DISPLAY_NAME_CHARS: usize = 96;

/// Lifecycle state of an outgoing or incoming file/folder transfer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferStatus {
    PendingApproval,
    Transferring,
    Completed,
    Rejected,
    Failed(String),
    Cancelled,
}

/// Public snapshot of a single file/folder batch transfer.
#[derive(Debug, Clone)]
pub struct TransferRecord {
    pub id: String,
    pub is_outgoing: bool,
    pub peer_ip: String,
    pub peer_host: String,
    pub batch_name: String,
    pub file_count: usize,
    pub total_bytes: u64,
    pub transferred_bytes: u64,
    pub speed_bytes_per_sec: f64,
    pub status: TransferStatus,
    pub save_path: Option<PathBuf>,
    pub created_at_ms: u64,
}

/// Public snapshot of a quick clipboard / text snippet exchange.
#[derive(Debug, Clone)]
pub struct TextClipRecord {
    pub id: String,
    pub from_host: String,
    pub peer_ip: String,
    pub text: String,
    pub timestamp_ms: u64,
    pub is_outgoing: bool,
}

#[derive(Debug, Clone)]
struct SendFileItem {
    abs_path: PathBuf,
    rel_path: String,
    size: u64,
}

struct SharedTransferState {
    local_hostname: String,
    allowed_peer_ip: Mutex<Option<IpAddr>>,
    save_dir: Mutex<PathBuf>,
    auto_accept: AtomicBool,
    active_connections: AtomicUsize,
    transfers: Mutex<Vec<TransferRecord>>,
    clips: Mutex<Vec<TextClipRecord>>,
    cancel_flags: Mutex<HashMap<String, Arc<AtomicBool>>>,
    pending_approvals: Mutex<HashMap<String, Sender<bool>>>,
    last_notice: Mutex<Option<String>>,
    shutdown: AtomicBool,
}

impl SharedTransferState {
    fn new(local_hostname: String, save_dir: PathBuf, auto_accept: bool) -> Self {
        Self {
            local_hostname,
            allowed_peer_ip: Mutex::new(None),
            save_dir: Mutex::new(save_dir),
            auto_accept: AtomicBool::new(auto_accept),
            active_connections: AtomicUsize::new(0),
            transfers: Mutex::new(Vec::new()),
            clips: Mutex::new(Vec::new()),
            cancel_flags: Mutex::new(HashMap::new()),
            pending_approvals: Mutex::new(HashMap::new()),
            last_notice: Mutex::new(None),
            shutdown: AtomicBool::new(false),
        }
    }

    fn is_peer_allowed(&self, ip: IpAddr) -> bool {
        self.allowed_peer_ip
            .lock()
            .ok()
            .and_then(|g| *g)
            .map(|allowed| allowed == ip)
            .unwrap_or(false)
    }

    fn try_acquire_connection(self: &Arc<Self>) -> Option<ActiveConnectionGuard> {
        let mut cur = self.active_connections.load(Ordering::Acquire);
        loop {
            if cur >= MAX_CONCURRENT_CONNECTIONS {
                return None;
            }
            match self.active_connections.compare_exchange_weak(
                cur,
                cur + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    return Some(ActiveConnectionGuard {
                        shared: Arc::clone(self),
                    });
                }
                Err(actual) => cur = actual,
            }
        }
    }

    fn set_notice(&self, msg: String) {
        if let Ok(mut guard) = self.last_notice.lock() {
            *guard = Some(msg);
        }
    }

    fn take_notice(&self) -> Option<String> {
        self.last_notice.lock().ok().and_then(|mut g| g.take())
    }

    fn insert_transfer(&self, record: TransferRecord) -> Arc<AtomicBool> {
        let cancel_flag = Arc::new(AtomicBool::new(false));
        if let Ok(mut flags) = self.cancel_flags.lock() {
            flags.insert(record.id.clone(), Arc::clone(&cancel_flag));
        }
        if let Ok(mut list) = self.transfers.lock() {
            list.insert(0, record);
            // Evict only finished entries from the tail so active/pending items are never orphaned.
            while list.len() > MAX_TRANSFER_HISTORY {
                if let Some(idx) = list.iter().rposition(|r| {
                    !matches!(
                        r.status,
                        TransferStatus::PendingApproval | TransferStatus::Transferring
                    )
                }) {
                    list.remove(idx);
                } else {
                    break;
                }
            }
        }
        cancel_flag
    }

    fn update_transfer<F>(&self, id: &str, f: F)
    where
        F: FnOnce(&mut TransferRecord),
    {
        if let Ok(mut list) = self.transfers.lock() {
            if let Some(rec) = list.iter_mut().find(|r| r.id == id) {
                f(rec);
            }
        }
    }

    fn finish_transfer_cleanup(&self, id: &str) {
        if let Ok(mut flags) = self.cancel_flags.lock() {
            flags.remove(id);
        }
        if let Ok(mut pending) = self.pending_approvals.lock() {
            pending.remove(id);
        }
    }

    fn push_clip(&self, clip: TextClipRecord) {
        if let Ok(mut list) = self.clips.lock() {
            list.insert(0, clip);
            if list.len() > MAX_CLIP_HISTORY {
                list.truncate(MAX_CLIP_HISTORY);
            }
        }
    }
}

struct ActiveConnectionGuard {
    shared: Arc<SharedTransferState>,
}

impl Drop for ActiveConnectionGuard {
    fn drop(&mut self) {
        self.shared
            .active_connections
            .fetch_sub(1, Ordering::AcqRel);
    }
}

/// Framed TCP service for bidirectional file/folder transfers and quick text clip sharing.
pub struct FileTransferService {
    bound_port: u16,
    bind_error: Option<String>,
    shared: Arc<SharedTransferState>,
    listener_handle: Mutex<Option<JoinHandle<()>>>,
}

impl FileTransferService {
    pub fn start(
        bind_port: u16,
        local_hostname: String,
        save_dir: PathBuf,
        auto_accept: bool,
    ) -> Result<Self, String> {
        let mut bind_error = None;
        let listener = match TcpListener::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, bind_port))
        {
            Ok(l) => l,
            Err(e) if bind_port != 0 => {
                bind_error = Some(format!(
                    "TCP 文件端口 {bind_port} 被占用 ({e})，已自动切换至随机端口"
                ));
                TcpListener::bind("0.0.0.0:0")
                    .map_err(|fe| format!("无法绑定 TCP 文件监听套接字: {fe}"))?
            }
            Err(e) => return Err(format!("无法绑定 TCP 文件监听套接字: {e}")),
        };

        let bound_port = listener
            .local_addr()
            .map(|a| a.port())
            .map_err(|e| format!("获取文件监听端口失败: {e}"))?;

        listener
            .set_nonblocking(true)
            .map_err(|e| format!("设置 TCP 监听非阻塞模式失败: {e}"))?;

        let shared = Arc::new(SharedTransferState::new(
            local_hostname,
            save_dir,
            auto_accept,
        ));
        let shared_accept = Arc::clone(&shared);

        let handle = thread::Builder::new()
            .name("lb-file-tcp-accept".to_string())
            .spawn(move || {
                while !shared_accept.shutdown.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, peer_addr)) => {
                            // Strictly isolate TCP file/clip reception to the connected peer IP.
                            if !shared_accept.is_peer_allowed(peer_addr.ip()) {
                                drop(stream);
                                continue;
                            }
                            let Some(conn_guard) = shared_accept.try_acquire_connection() else {
                                drop(stream);
                                continue;
                            };
                            // On Windows, accepted sockets inherit nonblocking mode from listener.
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_nodelay(true);
                            let shared_conn = Arc::clone(&shared_accept);
                            let _ = thread::Builder::new()
                                .name("lb-file-rx".to_string())
                                .spawn(move || {
                                    let _guard = conn_guard;
                                    handle_incoming_connection(stream, peer_addr, shared_conn);
                                });
                        }
                        Err(e) if e.kind() == ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(40));
                        }
                        Err(_) => {
                            thread::sleep(Duration::from_millis(100));
                        }
                    }
                }
            })
            .map_err(|e| format!("启动文件监听线程失败: {e}"))?;

        Ok(Self {
            bound_port,
            bind_error,
            shared,
            listener_handle: Mutex::new(Some(handle)),
        })
    }

    pub fn bound_port(&self) -> u16 {
        self.bound_port
    }

    pub fn bind_error(&self) -> Option<String> {
        self.bind_error.clone()
    }

    pub fn set_save_dir(&self, dir: PathBuf) {
        if let Ok(mut guard) = self.shared.save_dir.lock() {
            *guard = dir;
        }
    }

    /// Sets (or clears) the only remote peer IP allowed to connect to this TCP listener.
    pub fn set_allowed_peer_ip(&self, ip: Option<IpAddr>) {
        if let Ok(mut guard) = self.shared.allowed_peer_ip.lock() {
            *guard = ip;
        }
    }

    pub fn save_dir(&self) -> PathBuf {
        self.shared
            .save_dir
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|_| PathBuf::from("."))
    }

    pub fn set_auto_accept(&self, auto_accept: bool) {
        self.shared
            .auto_accept
            .store(auto_accept, Ordering::Relaxed);
    }

    pub fn auto_accept(&self) -> bool {
        self.shared.auto_accept.load(Ordering::Relaxed)
    }

    /// Sends one or more files and/or folders recursively to `target`.
    /// Spawns a background sender thread and returns the created `transfer_id`.
    pub fn send_paths(&self, target: SocketAddr, paths: Vec<PathBuf>) -> Result<String, String> {
        if paths.is_empty() {
            return Err("未选择任何文件或文件夹".to_string());
        }
        let (batch_name, items) = collect_files_to_send(&paths)?;
        let total_bytes: u64 = items.iter().map(|i| i.size).sum();
        let transfer_id = generate_unique_id("tx");

        let record = TransferRecord {
            id: transfer_id.clone(),
            is_outgoing: true,
            peer_ip: target.ip().to_string(),
            peer_host: target.ip().to_string(),
            batch_name: batch_name.clone(),
            file_count: items.len(),
            total_bytes,
            transferred_bytes: 0,
            speed_bytes_per_sec: 0.0,
            status: TransferStatus::PendingApproval,
            save_path: paths.first().cloned(),
            created_at_ms: now_unix_ms(),
        };

        let cancel_flag = self.shared.insert_transfer(record);
        let shared = Arc::clone(&self.shared);
        let tid = transfer_id.clone();

        thread::Builder::new()
            .name("lb-file-tx".to_string())
            .spawn(move || {
                run_outgoing_transfer(
                    target,
                    tid,
                    batch_name,
                    items,
                    total_bytes,
                    cancel_flag,
                    shared,
                );
            })
            .map_err(|e| format!("启动文件发送线程失败: {e}"))?;

        Ok(transfer_id)
    }

    /// Pushes a UTF-8 text/clipboard snippet to `target` asynchronously.
    pub fn send_text_clip(&self, target: SocketAddr, text: String) -> Result<String, String> {
        if text.is_empty() {
            return Err("发送文本不能为空".to_string());
        }
        if text.len() > MAX_TEXT_CLIP_FRAME_BYTES - 1024 {
            return Err("快捷文本过长（单次上限约 250 KB），请改用文件传输".to_string());
        }
        let id = generate_unique_id("clip");
        let ts = now_unix_ms();
        let from_host = self.shared.local_hostname.clone();
        let msg = TextClipMessage {
            id: id.clone(),
            from_host: from_host.clone(),
            text: text.clone(),
            timestamp_ms: ts,
        };

        let shared = Arc::clone(&self.shared);
        let clip_id = id.clone();

        thread::Builder::new()
            .name("lb-clip-tx".to_string())
            .spawn(move || {
                match TcpStream::connect_timeout(&target, CONNECT_TIMEOUT) {
                    Ok(mut stream) => {
                        let _ = stream.set_nodelay(true);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                        let send_res = write_tcp_magic(&mut stream)
                            .and_then(|_| write_json_frame(&mut stream, MSG_TEXT_CLIP, &msg))
                            .and_then(|_| stream.flush());
                        match send_res {
                            Ok(()) => {
                                // Wait briefly for optional ACK (best-effort)
                                let _ = read_frame(&mut stream, 1024);
                                shared.push_clip(TextClipRecord {
                                    id: clip_id,
                                    from_host,
                                    peer_ip: target.ip().to_string(),
                                    text,
                                    timestamp_ms: ts,
                                    is_outgoing: true,
                                });
                            }
                            Err(e) => {
                                shared.set_notice(format!("发送快捷文本失败: {e}"));
                            }
                        }
                    }
                    Err(e) => {
                        shared.set_notice(format!("连接对端发送文本失败 ({target}): {e}"));
                    }
                }
            })
            .map_err(|e| format!("启动文本发送线程失败: {e}"))?;

        Ok(id)
    }

    /// Accepts a pending incoming transfer by ID.
    pub fn accept_transfer(&self, id: &str) -> bool {
        let sender = self
            .shared
            .pending_approvals
            .lock()
            .ok()
            .and_then(|mut map| map.remove(id));
        if let Some(tx) = sender {
            tx.send(true).is_ok()
        } else {
            false
        }
    }

    /// Rejects a pending incoming transfer by ID.
    pub fn reject_transfer(&self, id: &str) -> bool {
        let sender = self
            .shared
            .pending_approvals
            .lock()
            .ok()
            .and_then(|mut map| map.remove(id));
        if let Some(tx) = sender {
            tx.send(false).is_ok()
        } else {
            false
        }
    }

    /// Cancels an active or pending transfer (either outgoing or incoming).
    pub fn cancel_transfer(&self, id: &str) -> bool {
        let mut acted = false;
        if let Ok(flags) = self.shared.cancel_flags.lock() {
            if let Some(flag) = flags.get(id) {
                flag.store(true, Ordering::Relaxed);
                acted = true;
            }
        }
        if let Ok(mut pending) = self.shared.pending_approvals.lock() {
            if let Some(tx) = pending.remove(id) {
                let _ = tx.send(false);
                acted = true;
            }
        }
        acted
    }

    pub fn transfers(&self) -> Vec<TransferRecord> {
        self.shared
            .transfers
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    pub fn clips(&self) -> Vec<TextClipRecord> {
        self.shared
            .clips
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    /// Consumes and returns the latest asynchronous notification/error (if any).
    pub fn take_notice(&self) -> Option<String> {
        self.shared.take_notice()
    }

    pub fn clear_finished_transfers(&self) {
        if let Ok(mut list) = self.shared.transfers.lock() {
            list.retain(|r| {
                matches!(
                    r.status,
                    TransferStatus::PendingApproval | TransferStatus::Transferring
                )
            });
        }
    }

    pub fn shutdown(&self) {
        self.shared.shutdown.store(true, Ordering::Relaxed);
        if let Ok(flags) = self.shared.cancel_flags.lock() {
            for flag in flags.values() {
                flag.store(true, Ordering::Relaxed);
            }
        }
        if let Ok(mut pending) = self.shared.pending_approvals.lock() {
            for (_, tx) in pending.drain() {
                let _ = tx.send(false);
            }
        }
        if let Ok(mut guard) = self.listener_handle.lock() {
            if let Some(handle) = guard.take() {
                let _ = handle.join();
            }
        }
    }
}

impl Drop for FileTransferService {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn collect_files_to_send(paths: &[PathBuf]) -> Result<(String, Vec<SendFileItem>), String> {
    let mut items = Vec::new();
    let mut used_rel_paths: HashSet<String> = HashSet::new();

    for path in paths {
        let meta = fs::symlink_metadata(path)
            .map_err(|e| format!("无法读取路径 {:?}: {e}", path))?;
        let root_name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .ok_or_else(|| format!("路径缺少有效名称: {:?}", path))?;

        if meta.is_file() {
            let rel = deduplicate_rel_path(&root_name, &mut used_rel_paths);
            items.push(SendFileItem {
                abs_path: path.clone(),
                rel_path: rel,
                size: meta.len(),
            });
        } else if meta.is_dir() {
            walk_directory(path, &root_name, &mut items, &mut used_rel_paths)?;
        }
    }

    if items.is_empty() {
        return Err("所选内容中不包含可发送的文件（空文件夹）".to_string());
    }

    let first_name = paths
        .first()
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "文件".to_string());
    let batch_name = if paths.len() == 1 {
        first_name
    } else {
        format!("{first_name} 等 {} 项", paths.len())
    };

    Ok((batch_name, items))
}

fn walk_directory(
    dir: &Path,
    rel_prefix: &str,
    out: &mut Vec<SendFileItem>,
    used: &mut HashSet<String>,
) -> Result<(), String> {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .map_err(|e| format!("无法读取目录 {:?}: {e}", dir))?
        .filter_map(|e| e.ok())
        .collect();
    entries.sort_by_key(|e| e.file_name());

    for entry in entries {
        let path = entry.path();
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(_) => continue,
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let rel = format!("{rel_prefix}/{name}");
        if meta.is_dir() {
            walk_directory(&path, &rel, out, used)?;
        } else if meta.is_file() {
            let unique_rel = deduplicate_rel_path(&rel, used);
            out.push(SendFileItem {
                abs_path: path,
                rel_path: unique_rel,
                size: meta.len(),
            });
        }
    }
    Ok(())
}

fn deduplicate_rel_path(candidate: &str, used: &mut HashSet<String>) -> String {
    if used.insert(candidate.to_string()) {
        return candidate.to_string();
    }
    let p = Path::new(candidate);
    let parent = p
        .parent()
        .map(|d| d.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default();
    let stem = p
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());
    let ext = p.extension().map(|e| e.to_string_lossy().into_owned());

    let mut idx = 1u64;
    loop {
        let fname = match &ext {
            Some(e) => format!("{stem} ({idx}).{e}"),
            None => format!("{stem} ({idx})"),
        };
        let next = if parent.is_empty() {
            fname
        } else {
            format!("{parent}/{fname}")
        };
        if used.insert(next.clone()) {
            return next;
        }
        idx += 1;
    }
}

fn run_outgoing_transfer(
    target: SocketAddr,
    transfer_id: String,
    batch_name: String,
    items: Vec<SendFileItem>,
    total_bytes: u64,
    cancel_flag: Arc<AtomicBool>,
    shared: Arc<SharedTransferState>,
) {
    let result = run_outgoing_transfer_inner(
        target,
        &transfer_id,
        &batch_name,
        &items,
        total_bytes,
        &cancel_flag,
        &shared,
    );

    if let Err(err) = result {
        match err {
            TransferAbort::Cancelled => {
                shared.update_transfer(&transfer_id, |r| {
                    r.status = TransferStatus::Cancelled;
                    r.speed_bytes_per_sec = 0.0;
                });
            }
            TransferAbort::Rejected => {
                shared.update_transfer(&transfer_id, |r| {
                    r.status = TransferStatus::Rejected;
                    r.speed_bytes_per_sec = 0.0;
                });
            }
            TransferAbort::Failed(msg) => {
                shared.update_transfer(&transfer_id, |r| {
                    r.status = TransferStatus::Failed(msg);
                    r.speed_bytes_per_sec = 0.0;
                });
            }
        }
    }
    shared.finish_transfer_cleanup(&transfer_id);
}

enum TransferAbort {
    Cancelled,
    Rejected,
    Failed(String),
}

fn run_outgoing_transfer_inner(
    target: SocketAddr,
    transfer_id: &str,
    batch_name: &str,
    items: &[SendFileItem],
    total_bytes: u64,
    cancel_flag: &AtomicBool,
    shared: &SharedTransferState,
) -> Result<(), TransferAbort> {
    let mut stream = TcpStream::connect_timeout(&target, CONNECT_TIMEOUT)
        .map_err(|e| TransferAbort::Failed(format!("连接对端失败: {e}")))?;
    let _ = stream.set_nodelay(true);
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));

    write_tcp_magic(&mut stream)
        .map_err(|e| TransferAbort::Failed(format!("发送协议头失败: {e}")))?;

    let offer = TransferOffer {
        transfer_id: transfer_id.to_string(),
        from_host: shared.local_hostname.clone(),
        batch_name: batch_name.to_string(),
        files: items
            .iter()
            .map(|i| OfferFileEntry {
                rel_path: i.rel_path.clone(),
                size: i.size,
            })
            .collect(),
        total_bytes,
    };

    write_json_frame(&mut stream, MSG_OFFER, &offer)
        .map_err(|e| TransferAbort::Failed(format!("发送传输请求失败: {e}")))?;
    stream
        .flush()
        .map_err(|e| TransferAbort::Failed(format!("刷新请求失败: {e}")))?;

    // Wait for MSG_ACCEPT or MSG_REJECT while remaining responsive to local cancellation.
    let wait_start = Instant::now();
    loop {
        if cancel_flag.load(Ordering::Relaxed) || shared.shutdown.load(Ordering::Relaxed) {
            let _ = write_frame(&mut stream, MSG_CANCEL, &[]);
            let _ = stream.flush();
            return Err(TransferAbort::Cancelled);
        }
        if wait_start.elapsed() > APPROVAL_WAIT_TIMEOUT {
            let _ = write_frame(&mut stream, MSG_CANCEL, &[]);
            return Err(TransferAbort::Failed("等待对方确认超时".to_string()));
        }

        match peek_has_data(&stream) {
            Ok(false) => {
                thread::sleep(Duration::from_millis(50));
                continue;
            }
            Ok(true) => {
                let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
                let (msg_type, payload) = read_frame(&mut stream, MAX_CONTROL_FRAME_BYTES)
                    .map_err(|e| TransferAbort::Failed(format!("等待对方响应失败: {e}")))?;
                match msg_type {
                    MSG_ACCEPT => break,
                    MSG_REJECT => return Err(TransferAbort::Rejected),
                    MSG_CANCEL => return Err(TransferAbort::Cancelled),
                    MSG_ERROR => {
                        let msg = serde_json::from_slice::<ErrorMessage>(&payload)
                            .map(|e| e.message)
                            .unwrap_or_else(|_| "对端返回错误".to_string());
                        return Err(TransferAbort::Failed(msg));
                    }
                    other => {
                        return Err(TransferAbort::Failed(format!(
                            "收到意外的握手消息类型: {other}"
                        )));
                    }
                }
            }
            Err(e) => {
                return Err(TransferAbort::Failed(format!("对端已断开连接: {e}")));
            }
        }
    }

    shared.update_transfer(transfer_id, |r| {
        r.status = TransferStatus::Transferring;
    });

    let mut chunk_buf = vec![0u8; FILE_CHUNK_SIZE];
    let mut total_sent: u64 = 0;
    let start_time = Instant::now();
    let mut speed_tracker = SpeedTracker::new();
    let mut last_cancel_peek = Instant::now();

    for (idx, item) in items.iter().enumerate() {
        if cancel_flag.load(Ordering::Relaxed) || shared.shutdown.load(Ordering::Relaxed) {
            let _ = write_frame(&mut stream, MSG_CANCEL, &[]);
            let _ = stream.flush();
            return Err(TransferAbort::Cancelled);
        }

        let header = FileHeaderMessage {
            file_index: idx,
            rel_path: item.rel_path.clone(),
            size: item.size,
        };
        if let Err(e) = write_json_frame(&mut stream, MSG_FILE_HEADER, &header) {
            return Err(classify_tx_write_error(&mut stream, e));
        }

        let mut file = File::open(&item.abs_path)
            .map_err(|e| TransferAbort::Failed(format!("打开本地文件失败 ({}): {e}", item.rel_path)))?;
        let mut remaining = item.size;
        while remaining > 0 {
            if cancel_flag.load(Ordering::Relaxed) || shared.shutdown.load(Ordering::Relaxed) {
                let _ = write_frame(&mut stream, MSG_CANCEL, &[]);
                let _ = stream.flush();
                return Err(TransferAbort::Cancelled);
            }

            // Periodically check if receiver sent MSG_CANCEL without adding per-chunk overhead.
            if last_cancel_peek.elapsed() >= Duration::from_millis(100) {
                last_cancel_peek = Instant::now();
                if let Ok(true) = peek_has_data(&stream) {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    if let Ok((MSG_CANCEL, _)) = read_frame(&mut stream, 4096) {
                        return Err(TransferAbort::Cancelled);
                    }
                }
            }

            let to_read = (remaining as usize).min(FILE_CHUNK_SIZE);
            let n = file
                .read(&mut chunk_buf[..to_read])
                .map_err(|e| TransferAbort::Failed(format!("读取文件失败: {e}")))?;
            if n == 0 {
                return Err(TransferAbort::Failed(format!(
                    "文件长度在发送期间发生变化: {}",
                    item.rel_path
                )));
            }

            if let Err(e) = write_frame(&mut stream, MSG_FILE_CHUNK, &chunk_buf[..n]) {
                return Err(classify_tx_write_error(&mut stream, e));
            }

            remaining -= n as u64;
            total_sent += n as u64;
            if let Some(speed) = speed_tracker.sample(total_sent, start_time) {
                shared.update_transfer(transfer_id, |r| {
                    r.transferred_bytes = total_sent;
                    r.speed_bytes_per_sec = speed;
                });
            }
        }
    }

    if let Err(e) = write_frame(&mut stream, MSG_TRANSFER_DONE, &[]) {
        return Err(classify_tx_write_error(&mut stream, e));
    }
    stream
        .flush()
        .map_err(|e| TransferAbort::Failed(format!("刷新发送缓冲区失败: {e}")))?;

    // Wait for receiver's MSG_TRANSFER_DONE acknowledgment confirming all files flushed to disk.
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    match read_frame(&mut stream, MAX_CONTROL_FRAME_BYTES) {
        Ok((MSG_TRANSFER_DONE, _)) => {
            shared.update_transfer(transfer_id, |r| {
                r.transferred_bytes = total_bytes;
                r.speed_bytes_per_sec = 0.0;
                r.status = TransferStatus::Completed;
            });
            Ok(())
        }
        Ok((MSG_CANCEL, _)) => Err(TransferAbort::Cancelled),
        Ok((MSG_ERROR, payload)) => {
            let msg = serde_json::from_slice::<ErrorMessage>(&payload)
                .map(|e| e.message)
                .unwrap_or_else(|_| "对端写入失败".to_string());
            Err(TransferAbort::Failed(msg))
        }
        Ok((other, _)) => Err(TransferAbort::Failed(format!(
            "等待完成确认时收到异常帧: {other}"
        ))),
        Err(e) => Err(TransferAbort::Failed(format!("等待对端完成确认失败: {e}"))),
    }
}

fn classify_tx_write_error(stream: &mut TcpStream, err: io::Error) -> TransferAbort {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
    if let Ok((MSG_CANCEL, _)) = read_frame(stream, 4096) {
        return TransferAbort::Cancelled;
    }
    TransferAbort::Failed(format!("发送数据失败: {err}"))
}

fn handle_incoming_connection(
    mut stream: TcpStream,
    peer_addr: SocketAddr,
    shared: Arc<SharedTransferState>,
) {
    // Defense-in-depth peer IP check in case user disconnected immediately after accept().
    if !shared.is_peer_allowed(peer_addr.ip()) {
        return;
    }

    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));

    if read_tcp_magic(&mut stream).is_err() {
        return;
    }

    let (msg_type, payload_len) = match read_frame_header(&mut stream) {
        Ok(hdr) => hdr,
        Err(_) => return,
    };

    match msg_type {
        MSG_TEXT_CLIP => {
            if payload_len > MAX_TEXT_CLIP_FRAME_BYTES {
                return;
            }
            let payload = match read_frame_payload(&mut stream, payload_len) {
                Ok(p) => p,
                Err(_) => return,
            };
            if let Ok(clip) = serde_json::from_slice::<TextClipMessage>(&payload) {
                if clip.text.is_empty() || clip.text.len() > MAX_TEXT_CLIP_FRAME_BYTES {
                    return;
                }
                let clean_host = sanitize_display_text(&clip.from_host, MAX_DISPLAY_NAME_CHARS);
                let from_host = if clean_host.is_empty() {
                    peer_addr.ip().to_string()
                } else {
                    clean_host
                };
                shared.push_clip(TextClipRecord {
                    id: generate_unique_id("clip-rx"),
                    from_host,
                    peer_ip: peer_addr.ip().to_string(),
                    text: clip.text,
                    timestamp_ms: if clip.timestamp_ms == 0 {
                        now_unix_ms()
                    } else {
                        clip.timestamp_ms
                    },
                    is_outgoing: false,
                });
                let _ = write_frame(&mut stream, MSG_ACCEPT, &[]);
                let _ = stream.flush();
            }
        }
        MSG_OFFER => {
            if payload_len > MAX_OFFER_FRAME_BYTES {
                let _ = write_json_frame(
                    &mut stream,
                    MSG_ERROR,
                    &ErrorMessage {
                        message: "传输请求元数据过大".to_string(),
                    },
                );
                return;
            }
            let payload = match read_frame_payload(&mut stream, payload_len) {
                Ok(p) => p,
                Err(_) => return,
            };
            let offer: TransferOffer = match serde_json::from_slice(&payload) {
                Ok(o) => o,
                Err(e) => {
                    let _ = write_json_frame(
                        &mut stream,
                        MSG_ERROR,
                        &ErrorMessage {
                            message: format!("无效的传输请求: {e}"),
                        },
                    );
                    return;
                }
            };
            handle_incoming_offer(stream, peer_addr, offer, shared);
        }
        _ => {}
    }
}

fn handle_incoming_offer(
    mut stream: TcpStream,
    peer_addr: SocketAddr,
    offer: TransferOffer,
    shared: Arc<SharedTransferState>,
) {
    if offer.files.is_empty() || offer.files.len() > MAX_OFFER_FILE_COUNT {
        let _ = write_json_frame(
            &mut stream,
            MSG_ERROR,
            &ErrorMessage {
                message: "文件列表数量超出允许范围".to_string(),
            },
        );
        return;
    }

    // Validate EVERY relative path up front, reject duplicates (case-insensitive for Windows),
    // and use checked_add to prevent u64 overflow bypasses.
    let mut validated_rel_paths = Vec::with_capacity(offer.files.len());
    let mut seen_rel_paths: HashSet<String> = HashSet::with_capacity(offer.files.len());
    let mut sum_bytes: u64 = 0;
    for entry in &offer.files {
        let clean = match sanitize_rel_path(&entry.rel_path) {
            Ok(clean) => clean,
            Err(e) => {
                let _ = write_json_frame(
                    &mut stream,
                    MSG_ERROR,
                    &ErrorMessage {
                        message: format!("拒绝不安全的文件路径: {e}"),
                    },
                );
                return;
            }
        };
        let norm_key = clean.to_string_lossy().to_ascii_lowercase();
        if !seen_rel_paths.insert(norm_key) {
            let _ = write_json_frame(
                &mut stream,
                MSG_ERROR,
                &ErrorMessage {
                    message: format!("传输清单包含重复文件路径: {}", entry.rel_path),
                },
            );
            return;
        }
        validated_rel_paths.push(clean);
        sum_bytes = match sum_bytes.checked_add(entry.size) {
            Some(total) => total,
            None => {
                let _ = write_json_frame(
                    &mut stream,
                    MSG_ERROR,
                    &ErrorMessage {
                        message: "传输文件总大小溢出".to_string(),
                    },
                );
                return;
            }
        };
    }

    if sum_bytes != offer.total_bytes {
        let _ = write_json_frame(
            &mut stream,
            MSG_ERROR,
            &ErrorMessage {
                message: "传输元数据大小校验不匹配".to_string(),
            },
        );
        return;
    }

    // Always generate a fresh local transfer ID; never trust remote offer.transfer_id.
    let transfer_id = generate_unique_id("rx");
    let clean_host = sanitize_display_text(&offer.from_host, MAX_DISPLAY_NAME_CHARS);
    let peer_host = if clean_host.is_empty() {
        peer_addr.ip().to_string()
    } else {
        clean_host
    };
    let clean_batch = sanitize_display_text(&offer.batch_name, MAX_DISPLAY_NAME_CHARS);
    let batch_name = if clean_batch.is_empty() {
        "收到文件".to_string()
    } else {
        clean_batch
    };

    let auto_accept = shared.auto_accept.load(Ordering::Relaxed);
    let save_dir = shared
        .save_dir
        .lock()
        .map(|g| g.clone())
        .unwrap_or_else(|_| PathBuf::from("."));

    let initial_status = if auto_accept {
        TransferStatus::Transferring
    } else {
        TransferStatus::PendingApproval
    };

    let record = TransferRecord {
        id: transfer_id.clone(),
        is_outgoing: false,
        peer_ip: peer_addr.ip().to_string(),
        peer_host,
        batch_name,
        file_count: offer.files.len(),
        total_bytes: offer.total_bytes,
        transferred_bytes: 0,
        speed_bytes_per_sec: 0.0,
        status: initial_status,
        save_path: Some(save_dir.clone()),
        created_at_ms: now_unix_ms(),
    };

    let cancel_flag = shared.insert_transfer(record);

    if !auto_accept {
        let (decision_tx, decision_rx) = bounded::<bool>(1);
        if let Ok(mut pending) = shared.pending_approvals.lock() {
            pending.insert(transfer_id.clone(), decision_tx);
        }

        let wait_start = Instant::now();
        let approved = loop {
            if cancel_flag.load(Ordering::Relaxed) || shared.shutdown.load(Ordering::Relaxed) {
                let _ = write_frame(&mut stream, MSG_CANCEL, &[]);
                shared.update_transfer(&transfer_id, |r| {
                    r.status = TransferStatus::Cancelled;
                });
                shared.finish_transfer_cleanup(&transfer_id);
                return;
            }
            if wait_start.elapsed() > APPROVAL_WAIT_TIMEOUT {
                let _ = write_frame(&mut stream, MSG_REJECT, &[]);
                shared.update_transfer(&transfer_id, |r| {
                    r.status = TransferStatus::Rejected;
                });
                shared.finish_transfer_cleanup(&transfer_id);
                return;
            }

            // Check if sender cancelled while waiting for our approval.
            match peek_has_data(&stream) {
                Ok(true) => {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    if let Ok((MSG_CANCEL, _)) = read_frame(&mut stream, 4096) {
                        shared.update_transfer(&transfer_id, |r| {
                            r.status = TransferStatus::Cancelled;
                        });
                        shared.finish_transfer_cleanup(&transfer_id);
                        return;
                    }
                }
                Err(_) => {
                    shared.update_transfer(&transfer_id, |r| {
                        r.status = TransferStatus::Cancelled;
                    });
                    shared.finish_transfer_cleanup(&transfer_id);
                    return;
                }
                Ok(false) => {}
            }

            match decision_rx.recv_timeout(Duration::from_millis(80)) {
                Ok(decision) => break decision,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => break false,
            }
        };

        if !approved {
            let cancelled = cancel_flag.load(Ordering::Relaxed);
            let _ = write_frame(&mut stream, if cancelled { MSG_CANCEL } else { MSG_REJECT }, &[]);
            let _ = stream.flush();
            shared.update_transfer(&transfer_id, |r| {
                r.status = if cancelled {
                    TransferStatus::Cancelled
                } else {
                    TransferStatus::Rejected
                };
            });
            shared.finish_transfer_cleanup(&transfer_id);
            return;
        }
    }

    // Re-read save_dir in case user changed it while pending approval.
    let save_dir = shared
        .save_dir
        .lock()
        .map(|g| g.clone())
        .unwrap_or(save_dir);

    if let Err(e) = fs::create_dir_all(&save_dir) {
        let msg = format!("无法创建保存目录 {:?}: {e}", save_dir);
        let _ = write_json_frame(&mut stream, MSG_ERROR, &ErrorMessage { message: msg.clone() });
        shared.update_transfer(&transfer_id, |r| {
            r.status = TransferStatus::Failed(msg);
        });
        shared.finish_transfer_cleanup(&transfer_id);
        return;
    }

    if let Err(e) = write_frame(&mut stream, MSG_ACCEPT, &[]).and_then(|_| stream.flush()) {
        shared.update_transfer(&transfer_id, |r| {
            r.status = TransferStatus::Failed(format!("发送接受确认失败: {e}"));
        });
        shared.finish_transfer_cleanup(&transfer_id);
        return;
    }

    shared.update_transfer(&transfer_id, |r| {
        r.status = TransferStatus::Transferring;
        r.save_path = Some(save_dir.clone());
    });

    let rx_result = receive_offer_files(
        &mut stream,
        &transfer_id,
        &offer,
        &validated_rel_paths,
        &save_dir,
        &cancel_flag,
        &shared,
    );

    match rx_result {
        Ok(final_save_path) => {
            let _ = write_frame(&mut stream, MSG_TRANSFER_DONE, &[]);
            let _ = stream.flush();
            shared.update_transfer(&transfer_id, |r| {
                r.transferred_bytes = offer.total_bytes;
                r.speed_bytes_per_sec = 0.0;
                r.status = TransferStatus::Completed;
                r.save_path = Some(final_save_path);
            });
        }
        Err(TransferAbort::Cancelled) => {
            let _ = write_frame(&mut stream, MSG_CANCEL, &[]);
            let _ = stream.flush();
            shared.update_transfer(&transfer_id, |r| {
                r.speed_bytes_per_sec = 0.0;
                r.status = TransferStatus::Cancelled;
            });
        }
        Err(TransferAbort::Rejected) => {
            shared.update_transfer(&transfer_id, |r| {
                r.speed_bytes_per_sec = 0.0;
                r.status = TransferStatus::Rejected;
            });
        }
        Err(TransferAbort::Failed(msg)) => {
            let _ = write_json_frame(
                &mut stream,
                MSG_ERROR,
                &ErrorMessage {
                    message: msg.clone(),
                },
            );
            let _ = stream.flush();
            shared.update_transfer(&transfer_id, |r| {
                r.speed_bytes_per_sec = 0.0;
                r.status = TransferStatus::Failed(msg);
            });
        }
    }

    shared.finish_transfer_cleanup(&transfer_id);
}

fn receive_offer_files(
    stream: &mut TcpStream,
    transfer_id: &str,
    offer: &TransferOffer,
    validated_rel_paths: &[PathBuf],
    save_dir: &Path,
    cancel_flag: &AtomicBool,
    shared: &SharedTransferState,
) -> Result<PathBuf, TransferAbort> {
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let canonical_save_dir = fs::canonicalize(save_dir).ok();
    let mut total_received: u64 = 0;
    let start_time = Instant::now();
    let mut speed_tracker = SpeedTracker::new();
    let mut first_saved_file: Option<PathBuf> = None;

    for (expected_idx, (entry, rel_path)) in offer
        .files
        .iter()
        .zip(validated_rel_paths.iter())
        .enumerate()
    {
        if cancel_flag.load(Ordering::Relaxed) || shared.shutdown.load(Ordering::Relaxed) {
            return Err(TransferAbort::Cancelled);
        }

        let (msg_type, payload) = read_frame(stream, MAX_FILE_HEADER_FRAME_BYTES)
            .map_err(|e| TransferAbort::Failed(format!("读取文件头失败: {e}")))?;

        match msg_type {
            MSG_CANCEL => return Err(TransferAbort::Cancelled),
            MSG_FILE_HEADER => {}
            other => {
                return Err(TransferAbort::Failed(format!(
                    "期望文件头帧，收到类型 {other}"
                )));
            }
        }

        let header: FileHeaderMessage = serde_json::from_slice(&payload)
            .map_err(|e| TransferAbort::Failed(format!("解析文件头失败: {e}")))?;

        if header.file_index != expected_idx || header.size != entry.size {
            return Err(TransferAbort::Failed("文件索引或大小与请求不一致".to_string()));
        }

        // Defense-in-depth re-sanitization.
        let clean_rel = sanitize_rel_path(&header.rel_path)
            .map_err(|e| TransferAbort::Failed(format!("非法文件路径: {e}")))?;
        if clean_rel != *rel_path {
            return Err(TransferAbort::Failed("文件路径与请求清单不一致".to_string()));
        }

        let target_path = save_dir.join(&clean_rel);
        if let Some(parent) = target_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| TransferAbort::Failed(format!("创建子目录失败: {e}")))?;
            if let (Some(ref base_canon), Ok(parent_canon)) =
                (&canonical_save_dir, fs::canonicalize(parent))
            {
                if !parent_canon.starts_with(base_canon) {
                    return Err(TransferAbort::Failed("目标路径越界，已拒绝写入".to_string()));
                }
            }
        }

        let (mut out_file, actual_path) = create_unique_file(&target_path)
            .map_err(|e| TransferAbort::Failed(format!("创建目标文件失败: {e}")))?;
        if first_saved_file.is_none() {
            first_saved_file = Some(actual_path.clone());
        }

        let mut file_received: u64 = 0;
        while file_received < header.size {
            if cancel_flag.load(Ordering::Relaxed) || shared.shutdown.load(Ordering::Relaxed) {
                drop(out_file);
                let _ = fs::remove_file(&actual_path);
                return Err(TransferAbort::Cancelled);
            }

            let (chunk_type, chunk_data) = match read_frame(stream, MAX_CHUNK_FRAME_BYTES) {
                Ok(frame) => frame,
                Err(e) => {
                    drop(out_file);
                    let _ = fs::remove_file(&actual_path);
                    return Err(TransferAbort::Failed(format!("读取文件数据失败: {e}")));
                }
            };

            match chunk_type {
                MSG_CANCEL => {
                    drop(out_file);
                    let _ = fs::remove_file(&actual_path);
                    return Err(TransferAbort::Cancelled);
                }
                MSG_FILE_CHUNK => {
                    if chunk_data.is_empty() {
                        drop(out_file);
                        let _ = fs::remove_file(&actual_path);
                        return Err(TransferAbort::Failed(
                            "收到空数据块，已中止传输".to_string(),
                        ));
                    }
                    let chunk_len = chunk_data.len() as u64;
                    if file_received + chunk_len > header.size {
                        drop(out_file);
                        let _ = fs::remove_file(&actual_path);
                        return Err(TransferAbort::Failed("接收字节数超出声明文件大小".to_string()));
                    }
                    if let Err(e) = out_file.write_all(&chunk_data) {
                        drop(out_file);
                        let _ = fs::remove_file(&actual_path);
                        return Err(TransferAbort::Failed(format!("写入磁盘失败: {e}")));
                    }
                    file_received += chunk_len;
                    total_received += chunk_len;

                    if let Some(speed) = speed_tracker.sample(total_received, start_time) {
                        shared.update_transfer(transfer_id, |r| {
                            r.transferred_bytes = total_received;
                            r.speed_bytes_per_sec = speed;
                        });
                    }
                }
                other => {
                    drop(out_file);
                    let _ = fs::remove_file(&actual_path);
                    return Err(TransferAbort::Failed(format!(
                        "传输中收到意外消息类型: {other}"
                    )));
                }
            }
        }

        out_file
            .flush()
            .map_err(|e| TransferAbort::Failed(format!("刷新文件到磁盘失败: {e}")))?;
    }

    // Expect final MSG_TRANSFER_DONE frame.
    let (done_type, _) = read_frame(stream, MAX_CONTROL_FRAME_BYTES)
        .map_err(|e| TransferAbort::Failed(format!("等待传输结束标记失败: {e}")))?;
    match done_type {
        MSG_TRANSFER_DONE => {}
        MSG_CANCEL => return Err(TransferAbort::Cancelled),
        other => {
            return Err(TransferAbort::Failed(format!(
                "期望结束标记，收到类型 {other}"
            )));
        }
    }

    let final_path = if offer.files.len() == 1 {
        first_saved_file.unwrap_or_else(|| save_dir.to_path_buf())
    } else {
        // If all files live under one common top-level directory, point to that directory.
        let first_top = validated_rel_paths
            .first()
            .and_then(|p| p.components().next())
            .map(|c| c.as_os_str().to_os_string());
        let all_same_top = first_top.as_ref().is_some_and(|top| {
            validated_rel_paths.iter().all(|p| {
                p.components().count() > 1
                    && p.components().next().map(|c| c.as_os_str()) == Some(top.as_os_str())
            })
        });
        if all_same_top {
            save_dir.join(first_top.unwrap())
        } else {
            save_dir.to_path_buf()
        }
    };

    Ok(final_path)
}

/// Atomically creates a unique non-colliding file using `create_new(true)` so concurrent
/// transfers can never overwrite an existing file.
fn create_unique_file(desired: &Path) -> io::Result<(File, PathBuf)> {
    for _ in 0..10_000 {
        let candidate = unique_destination_path(desired);
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => return Ok((file, candidate)),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        ErrorKind::AlreadyExists,
        "unable to allocate unique destination filename",
    ))
}

/// Non-destructively checks if at least 1 byte is readable on `stream`, or if EOF/error occurred.
fn peek_has_data(stream: &TcpStream) -> io::Result<bool> {
    stream.set_nonblocking(true)?;
    let mut byte = [0u8; 1];
    let res = stream.peek(&mut byte);
    let _ = stream.set_nonblocking(false);
    match res {
        Ok(0) => Err(io::Error::new(
            ErrorKind::UnexpectedEof,
            "peer closed connection",
        )),
        Ok(_) => Ok(true),
        Err(e) if e.kind() == ErrorKind::WouldBlock => Ok(false),
        Err(e) => Err(e),
    }
}

struct SpeedTracker {
    last_time: Instant,
    last_bytes: u64,
    smoothed_bps: f64,
}

impl SpeedTracker {
    fn new() -> Self {
        Self {
            last_time: Instant::now(),
            last_bytes: 0,
            smoothed_bps: 0.0,
        }
    }

    fn sample(&mut self, current_bytes: u64, transfer_start: Instant) -> Option<f64> {
        let dt = self.last_time.elapsed().as_secs_f64();
        if dt < 0.08 && self.smoothed_bps > 0.0 {
            return None;
        }
        let delta = current_bytes.saturating_sub(self.last_bytes);
        let inst = if dt >= 0.02 {
            delta as f64 / dt
        } else {
            let total_dt = transfer_start.elapsed().as_secs_f64().max(0.001);
            current_bytes as f64 / total_dt
        };
        self.smoothed_bps = if self.smoothed_bps == 0.0 {
            inst
        } else {
            self.smoothed_bps * 0.6 + inst * 0.4
        };
        self.last_time = Instant::now();
        self.last_bytes = current_bytes;
        Some(self.smoothed_bps)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wait_for_status(
        svc: &FileTransferService,
        is_outgoing: bool,
        expected: &TransferStatus,
        timeout: Duration,
    ) -> TransferRecord {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(rec) = svc
                .transfers()
                .into_iter()
                .find(|r| r.is_outgoing == is_outgoing)
            {
                if &rec.status == expected {
                    return rec;
                }
                if let TransferStatus::Failed(ref msg) = rec.status {
                    panic!("unexpected transfer failure (outgoing={is_outgoing}): {msg}");
                }
            }
            thread::sleep(Duration::from_millis(20));
        }
        panic!(
            "timed out waiting for status {:?} (outgoing={is_outgoing}); current={:?}",
            expected,
            svc.transfers()
        );
    }

    #[test]
    fn test_localhost_tcp_multifile_and_nested_folder_transfer() {
        let root = std::env::temp_dir().join(generate_unique_id("lb-ft-test"));
        let src_dir = root.join("src");
        let dst_dir = root.join("dst");
        fs::create_dir_all(src_dir.join("project_dir").join("nested").join("deep")).unwrap();
        fs::create_dir_all(src_dir.join("project_dir").join("中文目录")).unwrap();
        fs::create_dir_all(&dst_dir).unwrap();

        let standalone_file = src_dir.join("hello.txt");
        let standalone_bytes = "你好 LanBridge! Localhost TCP multi-file test.\n".as_bytes();
        fs::write(&standalone_file, standalone_bytes).unwrap();

        // > 256KB multi-chunk deterministic binary files
        let root_bin_path = src_dir.join("project_dir").join("root_file.bin");
        let root_bin_bytes: Vec<u8> = (0..(600 * 1024))
            .map(|i| ((i * 31 + 17) % 251) as u8)
            .collect();
        fs::write(&root_bin_path, &root_bin_bytes).unwrap();

        let deep_bin_path = src_dir
            .join("project_dir")
            .join("nested")
            .join("deep")
            .join("data.bin");
        let deep_bin_bytes: Vec<u8> = (0..(310 * 1024))
            .map(|i| ((i * 73 + 5) % 256) as u8)
            .collect();
        fs::write(&deep_bin_path, &deep_bin_bytes).unwrap();

        let empty_path = src_dir
            .join("project_dir")
            .join("nested")
            .join("empty.txt");
        fs::write(&empty_path, b"").unwrap();

        let cn_path = src_dir
            .join("project_dir")
            .join("中文目录")
            .join("说明.txt");
        let cn_bytes = "嵌套中文目录与文件名完整性校验测试".as_bytes();
        fs::write(&cn_path, cn_bytes).unwrap();

        let receiver = FileTransferService::start(
            0,
            "ReceiverPC".to_string(),
            dst_dir.clone(),
            true,
        )
        .expect("start receiver");
        receiver.set_allowed_peer_ip(Some(IpAddr::V4(Ipv4Addr::LOCALHOST)));
        let sender = FileTransferService::start(
            0,
            "SenderPC".to_string(),
            root.join("sender_unused"),
            true,
        )
        .expect("start sender");

        let recv_addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, receiver.bound_port()));

        let tx_id = sender
            .send_paths(
                recv_addr,
                vec![standalone_file.clone(), src_dir.join("project_dir")],
            )
            .expect("start send_paths");
        assert!(!tx_id.is_empty());

        let tx_rec = wait_for_status(
            &sender,
            true,
            &TransferStatus::Completed,
            Duration::from_secs(10),
        );
        let rx_rec = wait_for_status(
            &receiver,
            false,
            &TransferStatus::Completed,
            Duration::from_secs(10),
        );

        assert_eq!(tx_rec.file_count, 5);
        assert_eq!(rx_rec.file_count, 5);
        assert_eq!(tx_rec.total_bytes, rx_rec.total_bytes);
        assert_eq!(rx_rec.transferred_bytes, rx_rec.total_bytes);

        // Verify byte-for-byte integrity across every file.
        assert_eq!(fs::read(dst_dir.join("hello.txt")).unwrap(), standalone_bytes);
        assert_eq!(
            fs::read(dst_dir.join("project_dir").join("root_file.bin")).unwrap(),
            root_bin_bytes
        );
        assert_eq!(
            fs::read(
                dst_dir
                    .join("project_dir")
                    .join("nested")
                    .join("deep")
                    .join("data.bin")
            )
            .unwrap(),
            deep_bin_bytes
        );
        assert_eq!(
            fs::read(dst_dir.join("project_dir").join("nested").join("empty.txt")).unwrap(),
            b""
        );
        assert_eq!(
            fs::read(dst_dir.join("project_dir").join("中文目录").join("说明.txt")).unwrap(),
            cn_bytes
        );

        // Send hello.txt a second time to verify collision auto-renaming never overwrites.
        let tx_id2 = sender
            .send_paths(recv_addr, vec![standalone_file.clone()])
            .expect("second send");
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if sender
                .transfers()
                .iter()
                .any(|r| r.id == tx_id2 && r.status == TransferStatus::Completed)
            {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(dst_dir.join("hello (1).txt").exists());
        assert_eq!(
            fs::read(dst_dir.join("hello (1).txt")).unwrap(),
            standalone_bytes
        );

        sender.shutdown();
        receiver.shutdown();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_localhost_tcp_manual_approval_reject_and_text_clip() {
        let root = std::env::temp_dir().join(generate_unique_id("lb-ft-approval"));
        let src_dir = root.join("src");
        let dst_dir = root.join("dst");
        fs::create_dir_all(&src_dir).unwrap();
        fs::create_dir_all(&dst_dir).unwrap();

        let sample = src_dir.join("doc.txt");
        fs::write(&sample, b"manual approval payload").unwrap();

        let receiver = FileTransferService::start(
            0,
            "ReceiverPC".to_string(),
            dst_dir.clone(),
            false, // manual approval required
        )
        .expect("start receiver");
        receiver.set_allowed_peer_ip(Some(IpAddr::V4(Ipv4Addr::LOCALHOST)));
        let sender = FileTransferService::start(
            0,
            "SenderPC".to_string(),
            root.join("unused"),
            false,
        )
        .expect("start sender");
        let recv_addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, receiver.bound_port()));

        // 1. Manual accept
        sender
            .send_paths(recv_addr, vec![sample.clone()])
            .expect("send 1");
        let pending = wait_for_status(
            &receiver,
            false,
            &TransferStatus::PendingApproval,
            Duration::from_secs(5),
        );
        assert!(receiver.accept_transfer(&pending.id));
        wait_for_status(
            &receiver,
            false,
            &TransferStatus::Completed,
            Duration::from_secs(5),
        );
        wait_for_status(
            &sender,
            true,
            &TransferStatus::Completed,
            Duration::from_secs(5),
        );
        assert_eq!(fs::read(dst_dir.join("doc.txt")).unwrap(), b"manual approval payload");

        // 2. Manual reject
        let tx2 = sender
            .send_paths(recv_addr, vec![sample.clone()])
            .expect("send 2");
        let deadline = Instant::now() + Duration::from_secs(5);
        let pending2_id = loop {
            if let Some(rec) = receiver
                .transfers()
                .into_iter()
                .find(|r| r.status == TransferStatus::PendingApproval)
            {
                break rec.id;
            }
            assert!(Instant::now() < deadline, "timed out waiting for second pending");
            thread::sleep(Duration::from_millis(20));
        };
        assert!(receiver.reject_transfer(&pending2_id));
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if sender
                .transfers()
                .iter()
                .any(|r| r.id == tx2 && r.status == TransferStatus::Rejected)
            {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(sender
            .transfers()
            .iter()
            .any(|r| r.id == tx2 && r.status == TransferStatus::Rejected));

        // 3. Text clip push
        sender
            .send_text_clip(recv_addr, "https://lan.local/测试链接".to_string())
            .expect("send clip");
        let deadline = Instant::now() + Duration::from_secs(5);
        while receiver.clips().is_empty() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        let rx_clips = receiver.clips();
        assert_eq!(rx_clips.len(), 1);
        assert_eq!(rx_clips[0].text, "https://lan.local/测试链接");
        assert_eq!(rx_clips[0].from_host, "SenderPC");
        assert!(!rx_clips[0].is_outgoing);

        sender.shutdown();
        receiver.shutdown();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_localhost_tcp_sender_cancel_while_pending() {
        let root = std::env::temp_dir().join(generate_unique_id("lb-ft-cancel"));
        let src_dir = root.join("src");
        let dst_dir = root.join("dst");
        fs::create_dir_all(&src_dir).unwrap();
        fs::create_dir_all(&dst_dir).unwrap();

        let sample = src_dir.join("cancel_me.bin");
        fs::write(&sample, vec![42u8; 4096]).unwrap();

        let receiver = FileTransferService::start(
            0,
            "ReceiverPC".to_string(),
            dst_dir.clone(),
            false,
        )
        .expect("start receiver");
        receiver.set_allowed_peer_ip(Some(IpAddr::V4(Ipv4Addr::LOCALHOST)));
        let sender = FileTransferService::start(
            0,
            "SenderPC".to_string(),
            root.join("unused"),
            false,
        )
        .expect("start sender");
        let recv_addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, receiver.bound_port()));

        let tx_id = sender
            .send_paths(recv_addr, vec![sample])
            .expect("send file");
        wait_for_status(
            &receiver,
            false,
            &TransferStatus::PendingApproval,
            Duration::from_secs(5),
        );

        assert!(sender.cancel_transfer(&tx_id));
        wait_for_status(
            &sender,
            true,
            &TransferStatus::Cancelled,
            Duration::from_secs(5),
        );
        wait_for_status(
            &receiver,
            false,
            &TransferStatus::Cancelled,
            Duration::from_secs(5),
        );
        assert!(!dst_dir.join("cancel_me.bin").exists());

        sender.shutdown();
        receiver.shutdown();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_tcp_rejects_unconnected_or_non_peer_ip() {
        let root = std::env::temp_dir().join(generate_unique_id("lb-ft-peer-iso"));
        let dst_dir = root.join("dst");
        fs::create_dir_all(&dst_dir).unwrap();

        let receiver = FileTransferService::start(
            0,
            "ReceiverPC".to_string(),
            dst_dir.clone(),
            true,
        )
        .expect("start receiver");
        let recv_addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, receiver.bound_port()));

        // Case 1: disconnected (allowed_peer_ip = None)
        {
            let mut stream = TcpStream::connect(recv_addr).expect("connect");
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let clip = TextClipMessage {
                id: "spoof".to_string(),
                from_host: "Attacker".to_string(),
                text: "injected clip".to_string(),
                timestamp_ms: now_unix_ms(),
            };
            let _ = write_tcp_magic(&mut stream);
            let _ = write_json_frame(&mut stream, MSG_TEXT_CLIP, &clip);
            let _ = stream.flush();
            assert!(read_frame(&mut stream, 1024).is_err());
        }

        // Case 2: connected to a different peer IP (192.168.1.99 != 127.0.0.1)
        receiver.set_allowed_peer_ip(Some(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 99))));
        {
            let mut stream = TcpStream::connect(recv_addr).expect("connect");
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let offer = TransferOffer {
                transfer_id: "spoof-tx".to_string(),
                from_host: "Attacker".to_string(),
                batch_name: "evil.txt".to_string(),
                files: vec![OfferFileEntry {
                    rel_path: "evil.txt".to_string(),
                    size: 4,
                }],
                total_bytes: 4,
            };
            let _ = write_tcp_magic(&mut stream);
            let _ = write_json_frame(&mut stream, MSG_OFFER, &offer);
            let _ = stream.flush();
            assert!(read_frame(&mut stream, 4096).is_err());
        }

        thread::sleep(Duration::from_millis(80));
        assert!(receiver.clips().is_empty());
        assert!(receiver.transfers().is_empty());
        assert!(!dst_dir.join("evil.txt").exists());

        receiver.shutdown();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_tcp_rejects_zero_byte_chunk_and_duplicate_rel_paths_and_uses_fresh_rx_id() {
        let root = std::env::temp_dir().join(generate_unique_id("lb-ft-dos"));
        let dst_dir = root.join("dst");
        fs::create_dir_all(&dst_dir).unwrap();

        let receiver = FileTransferService::start(
            0,
            "ReceiverPC".to_string(),
            dst_dir.clone(),
            true,
        )
        .expect("start receiver");
        receiver.set_allowed_peer_ip(Some(IpAddr::V4(Ipv4Addr::LOCALHOST)));
        let recv_addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, receiver.bound_port()));

        // 1. Duplicate rel_path (case-folded collision on Windows) must be rejected with MSG_ERROR.
        {
            let mut stream = TcpStream::connect(recv_addr).expect("connect dup");
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let offer = TransferOffer {
                transfer_id: "attacker-dup-id".to_string(),
                from_host: "Peer".to_string(),
                batch_name: "dup".to_string(),
                files: vec![
                    OfferFileEntry {
                        rel_path: "Notes.txt".to_string(),
                        size: 5,
                    },
                    OfferFileEntry {
                        rel_path: "notes.txt".to_string(),
                        size: 5,
                    },
                ],
                total_bytes: 10,
            };
            write_tcp_magic(&mut stream).unwrap();
            write_json_frame(&mut stream, MSG_OFFER, &offer).unwrap();
            stream.flush().unwrap();
            let (msg_type, _) = read_frame(&mut stream, MAX_CONTROL_FRAME_BYTES).unwrap();
            assert_eq!(msg_type, MSG_ERROR);
        }

        // 2. Oversized MSG_TEXT_CLIP (> 256 KiB) must be dropped without recording.
        {
            let mut stream = TcpStream::connect(recv_addr).expect("connect huge clip");
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            write_tcp_magic(&mut stream).unwrap();
            let huge = vec![b'a'; MAX_TEXT_CLIP_FRAME_BYTES + 128];
            let _ = write_frame(&mut stream, MSG_TEXT_CLIP, &huge);
            let _ = stream.flush();
            assert!(read_frame(&mut stream, 1024).is_err());
        }
        assert!(receiver.clips().is_empty());

        // 3. 0-byte MSG_FILE_CHUNK must abort cleanly, remove partial file, and use fresh rx-* ID.
        {
            let mut stream = TcpStream::connect(recv_addr).expect("connect zero chunk");
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let offer = TransferOffer {
                transfer_id: "untrusted-remote-id".to_string(),
                from_host: "Peer".to_string(),
                batch_name: "zero.bin".to_string(),
                files: vec![OfferFileEntry {
                    rel_path: "zero.bin".to_string(),
                    size: 16,
                }],
                total_bytes: 16,
            };
            write_tcp_magic(&mut stream).unwrap();
            write_json_frame(&mut stream, MSG_OFFER, &offer).unwrap();
            stream.flush().unwrap();
            let (ack_type, _) = read_frame(&mut stream, MAX_CONTROL_FRAME_BYTES).unwrap();
            assert_eq!(ack_type, MSG_ACCEPT);

            let fh = FileHeaderMessage {
                file_index: 0,
                rel_path: "zero.bin".to_string(),
                size: 16,
            };
            write_json_frame(&mut stream, MSG_FILE_HEADER, &fh).unwrap();
            // Send illegal 0-byte chunk!
            write_frame(&mut stream, MSG_FILE_CHUNK, &[]).unwrap();
            stream.flush().unwrap();

            let (err_type, _) = read_frame(&mut stream, MAX_CONTROL_FRAME_BYTES).unwrap();
            assert_eq!(err_type, MSG_ERROR);
        }

        let deadline = Instant::now() + Duration::from_secs(2);
        let rec = loop {
            if let Some(r) = receiver.transfers().into_iter().next() {
                if matches!(r.status, TransferStatus::Failed(_)) {
                    break r;
                }
            }
            assert!(Instant::now() < deadline, "expected failed transfer record");
            thread::sleep(Duration::from_millis(20));
        };
        assert!(
            rec.id.starts_with("rx-"),
            "receiver must generate fresh rx-* ID, got {}",
            rec.id
        );
        assert_ne!(rec.id, "untrusted-remote-id");
        assert!(!dst_dir.join("zero.bin").exists());

        receiver.shutdown();
        let _ = fs::remove_dir_all(&root);
    }
}

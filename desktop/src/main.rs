use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gpui_kit::assets::Assets;
use gpui_kit::*;

const BAUD_RATE: u32 = 115200;
const TCP_PORT: u16 = 9000;

/// 一帧 IMU 数据: $IMU,ax,ay,az,gx,gy,gz,temp(0.1℃)
#[derive(Clone, Copy, Default)]
struct ImuSample {
    ax: i16,
    ay: i16,
    az: i16,
    gx: i16,
    gy: i16,
    gz: i16,
    temp: i16,
}

/// 后台线程写入、UI 线程读取的通道状态
#[derive(Default)]
struct ChannelState {
    connected: bool,
    source: String,
    packets: u64,
    last: Option<ImuSample>,
    last_raw: String,
    last_time: Option<Instant>,
    note: Option<String>,
}

/// UI 渲染用的状态快照
#[derive(Clone)]
struct ChannelView {
    connected: bool,
    source: String,
    packets: u64,
    last: Option<ImuSample>,
    last_raw: String,
    age_ms: Option<u128>,
    note: Option<String>,
}

impl Default for ChannelView {
    fn default() -> Self {
        Self {
            connected: false,
            source: String::new(),
            packets: 0,
            last: None,
            last_raw: String::new(),
            age_ms: None,
            note: None,
        }
    }
}

impl ChannelView {
    fn snapshot(ch: &ChannelState) -> Self {
        Self {
            connected: ch.connected,
            source: ch.source.clone(),
            packets: ch.packets,
            last: ch.last,
            last_raw: ch.last_raw.clone(),
            age_ms: ch.last_time.map(|t| t.elapsed().as_millis()),
            note: ch.note.clone(),
        }
    }
}

fn parse_imu(line: &str) -> Option<ImuSample> {
    let rest = line.trim().strip_prefix("$IMU,")?;
    let vals: Vec<i16> = rest
        .split(',')
        .map(|s| s.trim().parse::<i16>())
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    if vals.len() < 7 {
        return None;
    }
    Some(ImuSample {
        ax: vals[0],
        ay: vals[1],
        az: vals[2],
        gx: vals[3],
        gy: vals[4],
        gz: vals[5],
        temp: vals[6],
    })
}

fn handle_line(state: &Arc<Mutex<ChannelState>>, line: &str) {
    let Some(sample) = parse_imu(line) else {
        return;
    };
    let mut ch = state.lock().unwrap();
    ch.packets += 1;
    ch.last = Some(sample);
    ch.last_raw = line.trim().to_string();
    ch.last_time = Some(Instant::now());
    ch.note = None;
}

fn find_serial_port() -> Option<String> {
    if let Ok(p) = std::env::var("PANDORA_SERIAL") {
        if Path::new(&p).exists() {
            return Some(p);
        }
    }
    for i in 0..8 {
        let p = format!("/dev/ttyACM{i}");
        if Path::new(&p).exists() {
            return Some(p);
        }
    }
    None
}

/// USB 串口通道: 读取 ST-Link 虚拟串口 (USART1, 115200) 上的 IMU 文本帧
fn serial_thread(state: Arc<Mutex<ChannelState>>) {
    loop {
        let Some(path) = find_serial_port() else {
            {
                let mut ch = state.lock().unwrap();
                ch.connected = false;
                ch.source = "自动检测 /dev/ttyACM*".into();
                ch.note = Some("未找到串口设备，等待接入...".into());
            }
            thread::sleep(Duration::from_secs(1));
            continue;
        };
        {
            let mut ch = state.lock().unwrap();
            ch.connected = false;
            ch.source = format!("{} @ {}", path, BAUD_RATE);
            ch.note = Some("正在打开串口...".into());
        }
        match serialport::new(&path, BAUD_RATE)
            .timeout(Duration::from_millis(100))
            .open()
        {
            Ok(mut port) => {
                {
                    let mut ch = state.lock().unwrap();
                    ch.connected = true;
                    ch.note = None;
                }
                let mut acc: Vec<u8> = Vec::new();
                let mut buf = [0u8; 256];
                loop {
                    match port.read(&mut buf) {
                        Ok(0) => thread::sleep(Duration::from_millis(20)),
                        Ok(n) => {
                            acc.extend_from_slice(&buf[..n]);
                            while let Some(pos) = acc.iter().position(|&b| b == b'\n') {
                                let line_bytes: Vec<u8> = acc.drain(..=pos).collect();
                                let line = String::from_utf8_lossy(&line_bytes);
                                handle_line(&state, &line);
                            }
                            if acc.len() > 4096 {
                                acc.clear();
                            }
                        }
                        Err(e) if e.kind() == ErrorKind::TimedOut => {}
                        Err(e) => {
                            let mut ch = state.lock().unwrap();
                            ch.connected = false;
                            ch.note = Some(format!("串口读取错误: {}", e));
                            break;
                        }
                    }
                }
            }
            Err(e) => {
                let mut ch = state.lock().unwrap();
                ch.connected = false;
                ch.note = Some(format!("打开串口失败: {}", e));
            }
        }
        thread::sleep(Duration::from_secs(1));
    }
}

fn handle_tcp_client(state: &Arc<Mutex<ChannelState>>, mut stream: TcpStream) {
    let peer = stream
        .peer_addr()
        .map(|a| a.to_string())
        .unwrap_or_else(|_| "?".into());
    let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
    {
        let mut ch = state.lock().unwrap();
        ch.connected = true;
        ch.source = format!("TCP :{} <- {}", TCP_PORT, peer);
        ch.note = None;
    }
    let mut acc: Vec<u8> = Vec::new();
    let mut buf = [0u8; 256];
    let mut last_time_sync: Option<Instant> = None;
    loop {
        // 连接建立后立即同步一次 UTC 时间, 之后每 10s 刷新; 固件用 $TIME,<unix_utc> 设置 RTC
        if last_time_sync.map_or(true, |t| t.elapsed() >= Duration::from_secs(10)) {
            let secs = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            if let Err(e) = stream.write_all(format!("$TIME,{}\n", secs).as_bytes()) {
                let mut ch = state.lock().unwrap();
                ch.connected = false;
                ch.source = format!("监听 0.0.0.0:{}", TCP_PORT);
                ch.note = Some(format!("连接 {} 写时间同步失败: {}", peer, e));
                break;
            }
            last_time_sync = Some(Instant::now());
        }
        match stream.read(&mut buf) {
            Ok(0) => {
                let mut ch = state.lock().unwrap();
                ch.connected = false;
                ch.source = format!("监听 0.0.0.0:{}", TCP_PORT);
                ch.note = Some(format!("连接 {} 已断开", peer));
                break;
            }
            Ok(n) => {
                acc.extend_from_slice(&buf[..n]);
                while let Some(pos) = acc.iter().position(|&b| b == b'\n') {
                    let line_bytes: Vec<u8> = acc.drain(..=pos).collect();
                    let line = String::from_utf8_lossy(&line_bytes);
                    handle_line(state, &line);
                }
                if acc.len() > 4096 {
                    acc.clear();
                }
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::TimedOut => {}
            Err(e) => {
                let mut ch = state.lock().unwrap();
                ch.connected = false;
                ch.source = format!("监听 0.0.0.0:{}", TCP_PORT);
                ch.note = Some(format!("连接 {} 错误: {}", peer, e));
                break;
            }
        }
    }
}

/// 网络通道: TCP 服务器 (双栈: 优先 [::]:9000, 失败回退 0.0.0.0:9000), 接收文本 IMU 帧
fn tcp_thread(state: Arc<Mutex<ChannelState>>) {
    loop {
        let (listener, bind_text) = match TcpListener::bind(("::", TCP_PORT)) {
            Ok(l) => (l, format!("[::]:{}", TCP_PORT)),
            Err(_) => match TcpListener::bind(("0.0.0.0", TCP_PORT)) {
                Ok(l) => (l, format!("0.0.0.0:{}", TCP_PORT)),
                Err(e) => {
                    let mut ch = state.lock().unwrap();
                    ch.connected = false;
                    ch.source = format!("TCP :{}", TCP_PORT);
                    ch.note = Some(format!("监听失败: {}", e));
                    drop(ch);
                    thread::sleep(Duration::from_secs(1));
                    continue;
                }
            },
        };
        {
            let mut ch = state.lock().unwrap();
            ch.connected = false;
            ch.source = format!("监听 {}", bind_text);
            ch.note = Some("等待 TCP 连接...".into());
        }
        for stream in listener.incoming() {
            let Ok(stream) = stream else { break };
            handle_tcp_client(&state, stream);
        }
        thread::sleep(Duration::from_millis(500));
    }
}

struct PandoraView {
    usb_state: Arc<Mutex<ChannelState>>,
    net_state: Arc<Mutex<ChannelState>>,
    usb: ChannelView,
    net: ChannelView,
}

impl PandoraView {
    fn new(
        usb_state: Arc<Mutex<ChannelState>>,
        net_state: Arc<Mutex<ChannelState>>,
        cx: &mut Context<Self>,
    ) -> Self {
        let usb = ChannelView::snapshot(&usb_state.lock().unwrap());
        let net = ChannelView::snapshot(&net_state.lock().unwrap());
        cx.spawn(async move |this, cx| loop {
            cx.background_executor()
                .timer(Duration::from_millis(100))
                .await;
            let alive = this.update(cx, |view, cx| {
                let usb = ChannelView::snapshot(&view.usb_state.lock().unwrap());
                let net = ChannelView::snapshot(&view.net_state.lock().unwrap());
                view.usb = usb;
                view.net = net;
                cx.notify();
            });
            if alive.is_err() {
                break;
            }
        })
        .detach();
        Self {
            usb_state,
            net_state,
            usb,
            net,
        }
    }

    fn render_channel(&self, title: &str, accent: u32, ch: &ChannelView) -> impl IntoElement {
        let (status_text, status_bg) = if ch.connected {
            ("已连接", rgb(0x238636))
        } else {
            ("未连接", rgb(0x6E7681))
        };

        let mut card = div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .gap_2()
            .p_4()
            .rounded_lg()
            .bg(rgb(0x161B22))
            .border_1()
            .border_color(rgb(0x30363D))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_lg()
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(accent))
                            .child(title.to_string()),
                    )
                    .child(
                        div()
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .bg(status_bg)
                            .text_xs()
                            .text_color(rgb(0xFFFFFF))
                            .child(status_text),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(0x8B949E))
                    .child(ch.source.clone()),
            );

        if let Some(note) = &ch.note {
            card = card.child(
                div()
                    .text_xs()
                    .text_color(rgb(0xF85149))
                    .child(note.clone()),
            );
        }

        card = card.child(
            div()
                .flex()
                .gap_4()
                .text_xs()
                .text_color(rgb(0x8B949E))
                .child(format!("已收数据包: {}", ch.packets))
                .child(match ch.age_ms {
                    Some(ms) => format!("最后更新: {:.1}s 前", ms as f64 / 1000.0),
                    None => "最后更新: -".to_string(),
                }),
        );

        match ch.last {
            Some(s) => {
                let temp = s.temp as f64 / 10.0;
                card = card
                    .child(section_label("加速度 raw (±2g)"))
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(stat_box("AX", s.ax.to_string()))
                            .child(stat_box("AY", s.ay.to_string()))
                            .child(stat_box("AZ", s.az.to_string())),
                    )
                    .child(section_label("陀螺仪 raw (±2000dps)"))
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(stat_box("GX", s.gx.to_string()))
                            .child(stat_box("GY", s.gy.to_string()))
                            .child(stat_box("GZ", s.gz.to_string())),
                    )
                    .child(section_label("温度"))
                    .child(div().flex().gap_2().child(stat_box("TEMP ℃", format!("{:.1}", temp))))
                    .child(
                        div()
                            .pt_1()
                            .text_xs()
                            .text_color(rgb(0x6E7681))
                            .child(ch.last_raw.clone()),
                    );
            }
            None => {
                card = card.child(
                    div()
                        .py_6()
                        .flex()
                        .justify_center()
                        .text_sm()
                        .text_color(rgb(0x8B949E))
                        .child("等待数据..."),
                );
            }
        }

        card
    }
}

fn section_label(text: &str) -> impl IntoElement {
    div()
        .pt_1()
        .text_xs()
        .text_color(rgb(0x8B949E))
        .child(text.to_string())
}

fn stat_box(label: &str, value: String) -> impl IntoElement {
    div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .items_center()
        .gap_1()
        .py_2()
        .rounded_md()
        .bg(rgb(0x0D1117))
        .child(
            div()
                .text_xs()
                .text_color(rgb(0x8B949E))
                .child(label.to_string()),
        )
        .child(
            div()
                .text_sm()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(0xF0F6FC))
                .child(value),
        )
}

impl Render for PandoraView {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let usb_card = self.render_channel("USB 串口 (ST-Link VCP)", 0x58A6FF, &self.usb);
        let net_card = self.render_channel("网络 (TCP)", 0x3FB950, &self.net);

        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(0x0D1117))
            .text_color(rgb(0xC9D1D9))
            .p_5()
            .gap_4()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_2xl()
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(0xF0F6FC))
                            .child("Pandora IoT 数据节点"),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(rgb(0x8B949E))
                            .child("USB 串口 + TCP 双通道实时监控"),
                    ),
            )
            .child(div().flex().gap_4().flex_1().child(usb_card).child(net_card))
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(0x8B949E))
                    .child(format!(
                        "串口: 自动检测 /dev/ttyACM* (可用 PANDORA_SERIAL 指定) @ {} 波特率   |   TCP 监听: 0.0.0.0:{}   |   帧格式: $IMU,ax,ay,az,gx,gy,gz,temp(0.1℃)",
                        BAUD_RATE, TCP_PORT
                    )),
            )
    }
}

fn main() {
    let usb_state = Arc::new(Mutex::new(ChannelState::default()));
    let net_state = Arc::new(Mutex::new(ChannelState::default()));

    {
        let usb_state = usb_state.clone();
        thread::spawn(move || serial_thread(usb_state));
        let net_state = net_state.clone();
        thread::spawn(move || tcp_thread(net_state));
    }

    let usb_for_ui = usb_state.clone();
    let net_for_ui = net_state.clone();
    gpui_kit::application()
        .with_assets(Assets)
        .run(move |cx| {
            gpui_kit::init(cx);
            let usb = usb_for_ui.clone();
            let net = net_for_ui.clone();
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        point(px(120.0), px(120.0)),
                        size(px(980.0), px(640.0)),
                    ))),
                    titlebar: Some(TitlebarOptions {
                        title: Some("Pandora IoT 桌面端".into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                cx,
                move |_, cx| {
                    let usb = usb.clone();
                    let net = net.clone();
                    cx.new(|cx| PandoraView::new(usb, net, cx))
                },
            )
            .detach_and_log_err(cx);
        });
}

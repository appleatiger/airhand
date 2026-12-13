//! 单窗口会话。与桌面会话共用编码、拥塞控制和输入队列，但没有显示器采集、全局剪贴板、
//! 系统混音或虚拟外设。换窗口、锁屏、断线都先撤掉旧的输入目标。

use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use airhand_link::host::{Acks, Admitted, Flows, Platform, Request, Senders, Start};
use airhand_proto::session::{
    AppWindow, ApplicationState as State, ByeReason, HostHello, HostMsg, QualitySettings,
    stricter_short,
};
use anyhow::Result;
use tokio::time::{Interval, MissedTickBehavior};

use super::capture::{
    Source,
    window::{self, Target, Window},
};
use super::gate::DesktopGate;
use super::input::InjectorThread;
use super::pipeline::{self, Pipeline};
use super::{desktop, ending, power, session};

struct Selected {
    target: Arc<Target>,
    input: InjectorThread,
    pipeline: Option<Pipeline>,
    info: AppWindow,
    state: State,
    first_seq: u32,
    started: Instant,
}

pub(super) struct Application {
    session_id: u64,
    senders: Senders,
    presence: ending::Slot,
    identity: Option<(Arc<DesktopGate>, IpAddr, Admitted)>,
    flows: Arc<Flows>,
    settings: QualitySettings,
    limit: u16,
    tick: Interval,
    _awake: Option<power::Awake>,
    next_id: u32,
    choices: Vec<(Window, AppWindow)>,
    selected: Option<Selected>,
    initial_list: bool,
    locked: bool,
}

impl Application {
    pub(super) fn new(
        session_id: u64,
        senders: Senders,
        presence: ending::Slot,
        identity: (Arc<DesktopGate>, IpAddr, Admitted),
    ) -> Self {
        let mut tick = tokio::time::interval(Duration::from_millis(300));
        tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        Self {
            session_id,
            senders,
            presence,
            identity: Some(identity),
            flows: Arc::default(),
            settings: QualitySettings::default(),
            limit: 0,
            tick,
            _awake: None,
            next_id: 0,
            choices: Vec::new(),
            selected: None,
            initial_list: true,
            locked: false,
        }
    }

    fn quality(&self) -> QualitySettings {
        QualitySettings {
            draw_cursor: false,
            max_short: stricter_short(self.settings.max_short, self.limit),
            ..self.settings
        }
    }

    async fn clear(&mut self) {
        if let Some(mut s) = self.selected.take() {
            s.input.cancel();
            Pipeline::suspend(&mut s.pipeline).await;
        }
        self.limit = 0;
        self.choices.clear();
    }

    async fn list(&mut self, mut state: State) -> Result<()> {
        self.clear().await;
        self.initial_list = false;
        self.locked = !desktop::user_desktop();
        if self.locked {
            state = State::Locked;
        } else {
            self.choices = tokio::task::spawn_blocking(window::list).await?;
            for (_, item) in &mut self.choices {
                self.next_id = self
                    .next_id
                    .checked_add(1)
                    .ok_or_else(|| anyhow::anyhow!("window id space exhausted"))?;
                item.id = self.next_id;
            }
        }
        self.senders.out.send(&HostMsg::Applications {
            state,
            windows: self.choices.iter().map(|(_, info)| info.clone()).collect(),
            first_seq: 0,
        })?;
        Ok(())
    }

    fn report(&self) -> Result<()> {
        if let Some(s) = &self.selected {
            self.senders.out.send(&HostMsg::Applications {
                state: s.state,
                windows: vec![s.info.clone()],
                first_seq: s.first_seq,
            })?;
        }
        Ok(())
    }

    async fn select(&mut self, id: u32) -> Result<()> {
        if let Some(s) = &self.selected
            && s.target.id == id
        {
            s.target.activate();
            return self.refresh().await;
        }
        let Some((window, info)) = self.choices.iter().find(|(_, info)| info.id == id).cloned()
        else {
            return self.list(State::Closed).await;
        };
        self.clear().await;
        let target = Target::new(window, id);
        target.activate();
        let state = target.state();
        if !matches!(state, State::Active | State::Inactive | State::Minimized) {
            return self.list(state).await;
        }
        let Some(info) = window.selected(&info, state) else {
            return self.list(State::Closed).await;
        };
        self.selected = Some(Selected {
            input: InjectorThread::window(target.clone()),
            target,
            pipeline: None,
            info,
            state,
            first_seq: self.flows.get(0).unwrap().next_seq(),
            started: Instant::now(),
        });
        self.sync_video().await;
        self.report()
    }

    /// 暂停不取消选定的窗口；锁屏、目标关闭等仍由 refresh 处理。
    async fn sync_video(&mut self) {
        let settings = self.quality();
        let Some(s) = &mut self.selected else { return };
        if settings.video_paused {
            Pipeline::suspend(&mut s.pipeline).await;
        } else if let Some(p) = &s.pipeline {
            p.update_settings(settings);
        } else {
            s.started = Instant::now();
            s.pipeline = Some(Pipeline::start(pipeline::Config {
                stream: 0,
                display: Source::Window(s.target.clone()),
                settings,
                video: self.senders.video[0].clone(),
                out: self.senders.out.clone(),
                flow: self.flows.get(0).unwrap().clone(),
                cursor: Arc::default(),
            }));
        }
    }

    async fn refresh(&mut self) -> Result<()> {
        let Some(s) = &mut self.selected else {
            let locked = !desktop::user_desktop();
            if self.initial_list || self.locked != locked {
                self.list(State::Choose).await?;
            }
            return Ok(());
        };
        let state = s.target.state();
        if !matches!(state, State::Active | State::Inactive | State::Minimized) {
            return self.list(state).await;
        }
        if state == State::Minimized || s.pipeline.is_none() {
            s.started = Instant::now();
        } else if !s.target.ready() && s.started.elapsed() > Duration::from_secs(8) {
            return self.list(State::Failed).await;
        }
        let Some(info) = s.target.window.selected(&s.info, state) else {
            return self.list(State::Closed).await;
        };
        if s.state != state || s.info != info {
            if state != State::Active {
                s.input.release_all();
            }
            s.state = state;
            s.info = info;
            self.report()?;
        }
        Ok(())
    }
}

impl Platform for Application {
    type Event = ();

    fn acks(&self) -> Arc<dyn Acks> {
        self.flows.clone()
    }

    async fn start(&mut self, start: Start) -> Result<()> {
        self.settings = start.settings;
        let (hostname, os) = crate::sysinfo::host_identity();
        let codecs = tokio::task::spawn_blocking(super::encoder::available_codecs).await?;
        self.senders.out.send(&HostMsg::Hello(HostHello {
            hostname,
            os,
            version: crate::config::VERSION.into(),
            platform: session::PLATFORM,
            displays: vec![],
            current_display: 0,
            shown: vec![],
            streams: 1,
            locks: false,
            codecs,
            touch: false,
            actions: vec![],
        }))?;
        Ok(())
    }

    fn confirmed(&mut self) {
        if let Some((gate, ip, admitted)) = self.identity.take() {
            gate.admitted(self.session_id, ip, &admitted);
            self.presence.confirmed(self.session_id, false);
            self._awake = Some(power::keep_awake());
            self.tick.reset_immediately();
        }
    }

    async fn request(&mut self, req: Request) -> Result<()> {
        match req {
            Request::Application(id) if self.identity.is_none() => match id {
                Some(id) => self.select(id).await?,
                None => self.list(State::Choose).await?,
            },
            Request::ResizeApplication { id, size } if self.identity.is_none() => {
                if let Some(s) = &self.selected
                    && s.target.id == id
                    && s.pipeline.is_some()
                {
                    s.target.resize(size);
                }
            }
            Request::Input(events) => {
                if let Some(s) = &mut self.selected {
                    // 队列按显示器区分路；应用的注入器不使用这里的坐标，而在注入时取实时窗口位置。
                    s.input.handle(events, &[session::fallback_display()]);
                }
            }
            Request::Settings(settings) => {
                self.settings = settings;
                self.sync_video().await;
            }
            Request::View(streams) => {
                // 只接受第 0 路的大小，不接受选屏。
                if self.selected.is_some()
                    && let [v] = streams.as_slice()
                    && v.display == 0
                {
                    self.limit = v.max_short;
                    self.sync_video().await;
                }
            }
            Request::Keyframe(req) => {
                if let Some(p) = self.selected.as_ref().and_then(|s| s.pipeline.as_ref())
                    && req.is_none_or(|(stream, _)| stream == 0)
                {
                    p.request_keyframe(req.map(|(_, after)| after));
                }
            }
            Request::ClipboardFiles(offer) => offer.ready(),
            _ => {}
        }
        Ok(())
    }

    async fn next_event(&mut self) {
        self.tick.tick().await;
    }

    async fn event(&mut self, (): ()) -> Result<Option<ByeReason>> {
        if self.identity.is_none() {
            self.refresh().await?;
        }
        Ok(None)
    }

    fn video_stalled(&self) -> bool {
        self.selected.is_some() && self.flows.get(0).unwrap().ack_stalled()
    }

    async fn stop(mut self) {
        self.clear().await;
    }
}

//! The cloud panel: connected remotes, and the connect flow for OAuth
//! providers and NAS servers. The wizard (card 5) and Settings show it.

use std::time::Instant;

use gpui_kit::TestSupportExt;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::collapsible::Collapsible;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{Disableable, IconName, Sizable, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, AppContext, Context, Entity, InteractiveElement, IntoElement, ParentElement,
    Render, SharedString, Styled, Task, Window, div,
};
use revry_cloud::{NasKind, OAuthProvider};

use super::busy_line;
use crate::cloud::{self, CloudPaths, ConnectForm, Remote};
use crate::tokens::{Look, PROGRESS_TICK, size, space, text};
use crate::ui::widgets::{Segment, error_line, field_row, note, segmented};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Provider {
    OAuth(OAuthProvider),
    Nas(NasKind),
}

const PROVIDERS: [Provider; 7] = [
    Provider::OAuth(OAuthProvider::Drive),
    Provider::OAuth(OAuthProvider::Dropbox),
    Provider::OAuth(OAuthProvider::OneDrive),
    Provider::Nas(NasKind::Sftp),
    Provider::Nas(NasKind::WebDav),
    Provider::Nas(NasKind::Smb),
    Provider::Nas(NasKind::S3),
];
/// The first NAS entry of `PROVIDERS`.
const FIRST_NAS: usize = 3;

impl Provider {
    fn label(self) -> &'static str {
        match self {
            Self::OAuth(p) => p.label(),
            Self::Nas(k) => k.label(),
        }
    }
}

/// The remote list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Remotes {
    Loading,
    Ready(Vec<Remote>),
    Failed(String),
}

enum JobKind {
    Connect,
    Disconnect,
}

struct CloudJob {
    kind: JobKind,
    label: &'static str,
    since: Instant,
    /// The consent page of an OAuth connect, once rclone prints it.
    url: Option<String>,
    _tasks: Vec<Task<()>>,
}

struct Fields {
    client_id: Entity<InputState>,
    client_secret: Entity<InputState>,
    host: Entity<InputState>,
    user: Entity<InputState>,
    password: Entity<InputState>,
    key_file: Entity<InputState>,
    path: Entity<InputState>,
}

pub struct CloudPanel {
    paths: CloudPaths,
    remotes: Remotes,
    provider: usize,
    fields: Option<Fields>,
    job: Option<CloudJob>,
    error: Option<String>,
    done: Option<String>,
    /// The Google OAuth client drawer.
    advanced: bool,
}

impl CloudPanel {
    pub fn new(paths: CloudPaths, cx: &mut Context<Self>) -> Self {
        let mut panel = Self {
            paths,
            remotes: Remotes::Loading,
            provider: 1,
            fields: None,
            job: None,
            error: None,
            done: None,
            advanced: false,
        };
        panel.refresh(cx);
        panel
    }

    pub fn remotes(&self) -> &Remotes {
        &self.remotes
    }

    /// Read the remote list again.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        let paths = self.paths.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { cloud::list(&paths) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.remotes = match result {
                    Ok(list) => Remotes::Ready(list),
                    Err(e) => Remotes::Failed(cloud::error_text(&e)),
                };
                cx.notify();
            });
        })
        .detach();
    }

    fn ensure_fields(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.fields.is_some() {
            return;
        }
        let mut make = |placeholder: &'static str, masked: bool| {
            cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(placeholder)
                    .masked(masked)
            })
        };
        self.fields = Some(Fields {
            client_id: make("123456-abc.apps.googleusercontent.com", false),
            client_secret: make("Client secret", true),
            host: make("nas.local", false),
            user: make("User name", false),
            password: make("Password", true),
            key_file: make("~/.ssh/id_ed25519 (optional)", false),
            path: make("clips", false),
        });
    }

    fn form(&self, cx: &Context<Self>) -> Option<ConnectForm> {
        let f = self.fields.as_ref()?;
        let v = |e: &Entity<InputState>| e.read(cx).value().to_string();
        Some(match PROVIDERS[self.provider] {
            Provider::OAuth(provider) => ConnectForm::OAuth {
                provider,
                client_id: v(&f.client_id),
                client_secret: v(&f.client_secret),
            },
            Provider::Nas(kind) => ConnectForm::Nas {
                kind,
                host: v(&f.host),
                user: v(&f.user),
                password: v(&f.password),
                key_file: if kind == NasKind::Sftp {
                    v(&f.key_file)
                } else {
                    String::new()
                },
                path: v(&f.path),
            },
        })
    }

    fn pick(&mut self, ix: usize, cx: &mut Context<Self>) {
        if self.job.is_none() && self.provider != ix {
            self.provider = ix;
            self.error = None;
            self.done = None;
            cx.notify();
        }
    }

    fn connect(&mut self, cx: &mut Context<Self>) {
        if self.job.is_some() {
            return;
        }
        let Some(form) = self.form(cx) else {
            return;
        };
        self.done = None;
        if let Some(reason) = cloud::form_block(&form) {
            self.error = Some(reason.into());
            if PROVIDERS[self.provider] == Provider::OAuth(OAuthProvider::Drive) {
                self.advanced = true;
            }
            cx.notify();
            return;
        }
        self.error = None;
        let label = PROVIDERS[self.provider].label();
        let (tx, rx) = async_channel::unbounded::<String>();
        let paths = self.paths.clone();
        let work = cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    cloud::connect(&paths, &form, &mut |url| {
                        let _ = tx.try_send(url.to_string());
                    })
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.job = None;
                match result {
                    Ok(_) => this.done = Some(format!("Connected to {label}.")),
                    Err(e) => this.error = Some(cloud::error_text(&e)),
                }
                this.refresh(cx);
                cx.notify();
            });
        });
        let urls = cx.spawn(async move |this, cx| {
            while let Ok(url) = rx.recv().await {
                let _ = this.update(cx, |this, cx| {
                    cx.open_url(&url);
                    if let Some(job) = &mut this.job {
                        job.url = Some(url);
                    }
                    cx.notify();
                });
            }
        });
        self.job = Some(CloudJob {
            kind: JobKind::Connect,
            label,
            since: Instant::now(),
            url: None,
            _tasks: vec![work, urls, Self::ticker(cx)],
        });
        cx.notify();
    }

    fn disconnect(&mut self, remote: Remote, cx: &mut Context<Self>) {
        if self.job.is_some() {
            return;
        }
        self.error = None;
        self.done = None;
        let paths = self.paths.clone();
        let name = remote.name.clone();
        let label: &'static str = PROVIDERS
            .iter()
            .find(|p| p.label() == remote.label)
            .map_or("the remote", |p| p.label());
        let work = cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { cloud::disconnect(&paths, &name) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.job = None;
                match result {
                    Ok(()) => this.done = Some(format!("Disconnected {}.", remote.label)),
                    Err(e) => this.error = Some(cloud::error_text(&e)),
                }
                this.refresh(cx);
            });
        });
        self.job = Some(CloudJob {
            kind: JobKind::Disconnect,
            label,
            since: Instant::now(),
            url: None,
            _tasks: vec![work, Self::ticker(cx)],
        });
        cx.notify();
    }

    /// Redraw while a job runs, so the spinner shows after the delay.
    fn ticker(cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(PROGRESS_TICK).await;
                let busy = this.update(cx, |this, cx| {
                    cx.notify();
                    this.job.is_some()
                });
                if !matches!(busy, Ok(true)) {
                    return;
                }
            }
        })
    }

    fn render_remotes(&self, look: &Look, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.job.is_some();
        match &self.remotes {
            Remotes::Loading => h_flex()
                .id("remotes-loading")
                .gap(space::SM)
                .child(Spinner::new().xsmall().color(look.c(|p| p.text_muted)))
                .child(note("Reading the connected providers", look))
                .into_any_element(),
            Remotes::Failed(e) => v_flex()
                .items_start()
                .gap(space::SM)
                .child(error_line("remotes-error", e.clone(), look))
                .child(
                    Button::new("remotes-retry")
                        .small()
                        .outline()
                        .label("Check again")
                        .tooltip("Look for rclone and the providers again")
                        .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
                )
                .into_any_element(),
            Remotes::Ready(list) if list.is_empty() => note(
                "No provider yet. Connect one below, then upload clips from the stage.",
                look,
            )
            .id("remotes-empty")
            .into_any_element(),
            Remotes::Ready(list) => v_flex()
                .id("remotes")
                .border_1()
                .border_color(look.c(|p| p.border))
                .rounded(size::RADIUS)
                .children(list.iter().enumerate().map(|(ix, remote)| {
                    let r = remote.clone();
                    h_flex()
                        .id(("remote", ix))
                        .h(size::LANE)
                        .px(space::MD)
                        .gap(space::MD)
                        .when(ix > 0, |el| {
                            el.border_t_1().border_color(look.c(|p| p.border))
                        })
                        .child(
                            div()
                                .text_size(text::BODY)
                                .text_color(look.c(|p| p.text))
                                .child(remote.label.clone()),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .font_family(look.mono_font())
                                .text_size(text::DETAIL)
                                .text_color(look.c(|p| p.text_muted))
                                .child(remote.name.clone()),
                        )
                        .child(
                            Button::new(("disconnect", ix))
                                .xsmall()
                                .ghost()
                                .label("Disconnect")
                                .tooltip(if busy {
                                    format!(
                                        "Disconnect {}. Wait for the running step.",
                                        remote.label
                                    )
                                } else {
                                    format!("Disconnect {} and forget its sign-in", remote.label)
                                })
                                .disabled(busy)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.disconnect(r.clone(), cx)
                                })),
                        )
                }))
                .test_support()
                .into_any_element(),
        }
    }

    fn render_connect(&self, look: &Look, cx: &mut Context<Self>) -> AnyElement {
        let Some(f) = &self.fields else {
            return div().into_any_element();
        };
        let busy = self.job.is_some();
        let busy_reason = busy.then_some("Wait for the running step");
        let provider = PROVIDERS[self.provider];
        let group = |id: &'static str, range: std::ops::Range<usize>, cx: &mut Context<Self>| {
            let entity = cx.entity();
            let start = range.start;
            let segments = PROVIDERS[range.clone()]
                .iter()
                .map(|p| {
                    Segment::new(p.label(), format!("Connect {}", p.label()))
                        .disabled_because(busy_reason)
                })
                .collect();
            let selected = range
                .contains(&self.provider)
                .then(|| self.provider - start);
            segmented(
                id,
                segments,
                selected,
                size::PROVIDER_W,
                look,
                move |ix, _, cx| {
                    entity.update(cx, |this, cx| this.pick(start + ix, cx));
                },
            )
        };
        let pickers = v_flex()
            .gap(space::SM)
            .child(
                h_flex()
                    .gap(space::MD)
                    .child(div().w(size::NAS_LABEL_W).child(note("Cloud", look)))
                    .child(group("provider-cloud", 0..FIRST_NAS, cx)),
            )
            .child(
                h_flex()
                    .gap(space::MD)
                    .child(div().w(size::NAS_LABEL_W).child(note("Home NAS", look)))
                    .child(group("provider-nas", FIRST_NAS..PROVIDERS.len(), cx)),
            );
        let input = |label: &'static str, state: &Entity<InputState>| {
            h_flex()
                .gap(space::MD)
                .child(div().w(size::NAS_LABEL_W).child(note(label, look)))
                .child(
                    div()
                        .w(size::FIELD_W)
                        .child(Input::new(state).small().disabled(busy)),
                )
        };
        let form: AnyElement = match provider {
            Provider::OAuth(p) => {
                let drive = p == OAuthProvider::Drive;
                v_flex()
                    .gap(space::SM)
                    .child(note(
                        "Revry opens your browser to sign in. The sign-in stays in Revry's own \
                         rclone config, never in your global one.",
                        look,
                    ))
                    .when(drive, |el| {
                        el.child(
                            Button::new("oauth-advanced")
                                .xsmall()
                                .ghost()
                                .icon(if self.advanced {
                                    IconName::ChevronDown
                                } else {
                                    IconName::ChevronRight
                                })
                                .label("Advanced: your Google OAuth client")
                                .tooltip("Google Drive needs your own OAuth client ID and secret")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.advanced = !this.advanced;
                                    cx.notify();
                                })),
                        )
                        .child(
                            Collapsible::new()
                                .motion_id("oauth-drawer")
                                .open(self.advanced)
                                .content(
                                    v_flex()
                                        .gap(space::SM)
                                        .pl(space::LG)
                                        .child(note(
                                            "rclone has no shared Google client since 2026. \
                                             Create a Desktop OAuth client in the Google Cloud \
                                             console and paste its ID and secret here.",
                                            look,
                                        ))
                                        .child(input("Client ID", &f.client_id))
                                        .child(input("Client secret", &f.client_secret)),
                                ),
                        )
                    })
                    .into_any_element()
            }
            Provider::Nas(kind) => {
                let (host, user, secret, path) = match kind {
                    NasKind::S3 => ("Endpoint", "Access key", "Secret key", "Bucket"),
                    NasKind::WebDav => ("URL", "User", "Password", "Folder"),
                    _ => ("Host", "User", "Password", "Folder"),
                };
                let sftp = kind == NasKind::Sftp;
                v_flex()
                    .gap(space::SM)
                    .child(input(host, &f.host))
                    .child(input(user, &f.user))
                    .child(input(secret, &f.password))
                    .when(sftp, |el| {
                        el.child(
                            input("Key file", &f.key_file)
                                .id("sftp-key-file")
                                .test_support(),
                        )
                        .child(note("Password is optional when a key file is set.", look))
                    })
                    .child(input(path, &f.path))
                    .into_any_element()
            }
        };
        let action_label = match provider {
            Provider::OAuth(p) => format!("Connect {}", p.label()),
            Provider::Nas(_) => "Test connection".into(),
        };
        let action_tip: SharedString = match (provider, busy) {
            (_, true) => "Wait for the running step".into(),
            (Provider::OAuth(p), false) => {
                format!("Sign in to {} in your browser", p.label()).into()
            }
            (Provider::Nas(k), false) => {
                format!("Save the {} server and test the connection", k.label()).into()
            }
        };
        let status: Option<AnyElement> = self.job.as_ref().map(|job| match (&job.kind, provider) {
            (JobKind::Connect, Provider::OAuth(_)) => v_flex()
                .gap(space::XS)
                .child(busy_line(
                    "connect-busy",
                    job.since,
                    format!(
                        "Finish the sign-in to {} in your browser. Revry waits up to 5 minutes.",
                        job.label
                    ),
                    look,
                ))
                .when_some(job.url.clone(), |el, url| {
                    el.child(
                        Button::new("open-signin")
                            .xsmall()
                            .ghost()
                            .icon(IconName::ExternalLink)
                            .label("Open the sign-in page again")
                            .tooltip(url.clone())
                            .on_click(move |_, _, cx| cx.open_url(&url)),
                    )
                })
                .into_any_element(),
            (JobKind::Connect, Provider::Nas(_)) => busy_line(
                "connect-busy",
                job.since,
                format!("Testing the connection to {}", job.label),
                look,
            ),
            (JobKind::Disconnect, _) => busy_line(
                "connect-busy",
                job.since,
                format!("Disconnecting {}", job.label),
                look,
            ),
        });
        v_flex()
            .id("connect")
            .gap(space::MD)
            .child(pickers)
            .child(form)
            .child(
                h_flex().child(
                    Button::new("connect-provider")
                        .small()
                        .primary()
                        .label(action_label)
                        .tooltip(action_tip)
                        .disabled(busy)
                        .on_click(cx.listener(|this, _, _, cx| this.connect(cx))),
                ),
            )
            .children(status)
            .when_some(self.error.clone(), |el, e| {
                el.child(error_line("cloud-error", e, look))
            })
            .when_some(self.done.clone(), |el, d| {
                el.child(
                    div()
                        .id("cloud-done")
                        .text_size(text::DETAIL)
                        .text_color(look.c(|p| p.text))
                        .child(d)
                        .test_support(),
                )
            })
            .into_any_element()
    }
}

impl Render for CloudPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.ensure_fields(window, cx);
        let look = *Look::global(cx);
        let rclone_missing = matches!(&self.remotes, Remotes::Failed(_));
        v_flex()
            .id("cloud-panel")
            .w_full()
            .child(field_row(
                "Connected",
                Some(format!("Clips go to the {} folder.", cloud::UPLOAD_FOLDER).into()),
                self.render_remotes(&look, cx),
                &look,
            ))
            .when(!rclone_missing, |el| {
                el.child(field_row(
                    "Connect",
                    Some("Your own account or server. Revry has no cloud of its own.".into()),
                    self.render_connect(&look, cx),
                    &look,
                ))
            })
            .test_support()
    }
}

//! Upload: the popover in the action strip and the upload job. The
//! popover lists the connected remotes; a pick uploads the open clip into
//! the `revry` folder of the remote, with progress and Cancel in the strip.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Instant;

use gpui_kit::TestSupportExt;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::popover::Popover;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{Disableable, IconName, Selectable, Sizable, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::{
    Anchor, AnyElement, ClipboardItem, Context, Entity, InteractiveElement, IntoElement,
    ParentElement, Styled, div,
};

use super::jobs::{Job, JobKind, file_name};
use super::{Phase, Stage, StageEvent};
use crate::cloud::{self, Remote};
use crate::tokens::{Look, size, space, text};
use crate::ui::widgets::{Segment, error_line, note, segmented};
use revry_cloud::{Expiry, ShareHost};

/// The remote list of the popover.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UploadRemotes {
    Loading,
    Ready(Vec<Remote>),
    Failed(String),
}

impl Stage {
    pub fn upload_open(&self) -> bool {
        self.upload_open
    }

    pub fn upload_remotes(&self) -> &UploadRemotes {
        &self.remotes
    }

    /// Why Upload cannot run now, or `None`.
    pub fn upload_block(&self) -> Option<&'static str> {
        if self.phase != Phase::Ready {
            Some("The clip is still opening.")
        } else if self.job.is_some() {
            Some("Wait until the current save, shrink or upload ends.")
        } else {
            None
        }
    }

    pub fn share_expiry(&self) -> Expiry {
        self.share_expiry
    }

    pub fn open_upload(&mut self, cx: &mut Context<Self>) {
        if self.upload_block().is_none() {
            self.set_upload_open(true, cx);
        }
    }

    fn set_upload_open(&mut self, open: bool, cx: &mut Context<Self>) {
        self.upload_open = open;
        if open {
            self.shrink_open = false;
            self.load_remotes(cx);
        }
        cx.notify();
    }

    /// Read the remote list. Each open of the popover reads it again, so a
    /// provider connected in Settings shows at once.
    fn load_remotes(&mut self, cx: &mut Context<Self>) {
        self.remotes = UploadRemotes::Loading;
        let paths = self.cloud.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { cloud::list(&paths) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.remotes = match result {
                    Ok(list) => UploadRemotes::Ready(list),
                    Err(e) => UploadRemotes::Failed(cloud::error_text(&e)),
                };
                cx.notify();
            });
        })
        .detach();
    }

    /// Upload the open clip to `remote`.
    pub fn start_upload(&mut self, remote: Remote, cx: &mut Context<Self>) {
        if self.upload_block().is_some() {
            return;
        }
        let Some(clip) = &self.clip else {
            return;
        };
        let source = clip.path.clone();
        let progress = Arc::new(AtomicU32::new(0));
        let cancel = Arc::new(AtomicBool::new(false));
        let task = {
            let (paths, input) = (self.cloud.clone(), source.clone());
            let (progress, cancel) = (progress.clone(), cancel.clone());
            let remote = remote.clone();
            cx.spawn(async move |this, cx| {
                let name = remote.name.clone();
                let result = cx
                    .background_executor()
                    .spawn(async move {
                        cloud::upload(
                            &paths,
                            &input,
                            &name,
                            &mut |p| {
                                let f = p.percent() as f32 / 100.0;
                                progress.store(f.to_bits(), Ordering::Relaxed);
                            },
                            &cancel,
                        )
                    })
                    .await;
                let _ = this.update(cx, |this, cx| this.on_upload(result, &remote, cx));
            })
        };
        self.job_seq += 1;
        self.job = Some(Job {
            source,
            since: Instant::now(),
            kind: JobKind::Upload {
                label: remote.label.clone(),
                progress,
                cancel,
            },
            _task: task,
        });
        self.upload_open = false;
        Self::tick_while_busy(cx);
        cx.notify();
    }

    fn on_upload(
        &mut self,
        result: Result<(), revry_cloud::CloudError>,
        remote: &Remote,
        cx: &mut Context<Self>,
    ) {
        let Some(job) = self.job.take() else {
            return;
        };
        let name = file_name(&job.source);
        match result {
            Ok(()) => self.show_snack(
                false,
                format!(
                    "Uploaded to {}: {}/{name}",
                    remote.label,
                    cloud::UPLOAD_FOLDER
                ),
                cx,
            ),
            Err(revry_cloud::CloudError::Cancelled) => self.show_snack(
                false,
                "Upload cancelled. The remote keeps no part of the clip.".into(),
                cx,
            ),
            Err(e) => self.show_snack(
                true,
                format!(
                    "Upload to {} failed. {}",
                    remote.label,
                    cloud::error_text(&e)
                ),
                cx,
            ),
        }
    }

    /// Upload the open clip to a link host. The link goes to the clipboard.
    pub fn start_share(&mut self, host: ShareHost, cx: &mut Context<Self>) {
        if self.upload_block().is_some() {
            return;
        }
        let Some(clip) = &self.clip else {
            return;
        };
        let source = clip.path.clone();
        let progress = Arc::new(AtomicU32::new(0));
        let cancel = Arc::new(AtomicBool::new(false));
        let task = {
            let (paths, input) = (self.cloud.clone(), source.clone());
            let (progress, cancel) = (progress.clone(), cancel.clone());
            cx.spawn(async move |this, cx| {
                let result = cx
                    .background_executor()
                    .spawn(async move {
                        cloud::share(
                            &paths,
                            &input,
                            host,
                            &mut |p| {
                                let f = p.percent() as f32 / 100.0;
                                progress.store(f.to_bits(), Ordering::Relaxed);
                            },
                            &cancel,
                        )
                    })
                    .await;
                let _ = this.update(cx, |this, cx| this.on_share(result, host, cx));
            })
        };
        self.job_seq += 1;
        self.job = Some(Job {
            source,
            since: Instant::now(),
            kind: JobKind::Upload {
                label: host.name().into(),
                progress,
                cancel,
            },
            _task: task,
        });
        self.upload_open = false;
        Self::tick_while_busy(cx);
        cx.notify();
    }

    fn on_share(
        &mut self,
        result: Result<String, revry_cloud::CloudError>,
        host: ShareHost,
        cx: &mut Context<Self>,
    ) {
        if self.job.take().is_none() {
            return;
        }
        match result {
            Ok(url) => {
                cx.write_to_clipboard(ClipboardItem::new_string(url.clone()));
                self.show_snack(false, format!("Link copied: {url}"), cx);
            }
            Err(revry_cloud::CloudError::Cancelled) => {
                self.show_snack(false, "Upload cancelled. No link was made.".into(), cx)
            }
            Err(e) => self.show_snack(
                true,
                format!(
                    "Link upload to {} failed. {}",
                    host.name(),
                    cloud::error_text(&e)
                ),
                cx,
            ),
        }
    }

    pub(super) fn render_upload(&self, look: &Look, cx: &mut Context<Self>) -> AnyElement {
        let button = Button::new("upload")
            .small()
            .outline()
            .label("Upload")
            .dropdown_caret(true);
        if let Some(reason) = self.upload_block() {
            return button
                .tooltip(format!("Upload (Ctrl+U). {reason}"))
                .disabled(true)
                .into_any_element();
        }
        let stage = cx.entity();
        let entity = stage.clone();
        let look = *look;
        Popover::new("upload-popover")
            .anchor(Anchor::TopRight)
            .trigger(
                button
                    .tooltip("Upload to your cloud or NAS (Ctrl+U)")
                    .selected(self.upload_open),
            )
            .open(self.upload_open)
            .on_open_change(move |open, _, cx| {
                entity.update(cx, |this, cx| this.set_upload_open(*open, cx));
            })
            .content(move |_, _, cx| {
                let this = stage.read(cx);
                // One stat for each frame while the popover is open.
                let clip_bytes = this
                    .clip
                    .as_ref()
                    .and_then(|c| std::fs::metadata(&c.path).ok())
                    .map_or(0, |m| m.len());
                let trimmed = this.trim().is_some_and(|t| !t.is_full());
                let list: AnyElement = match &this.remotes {
                    UploadRemotes::Loading => h_flex()
                        .id("upload-loading")
                        .gap(space::SM)
                        .child(Spinner::new().xsmall().color(look.c(|p| p.text_muted)))
                        .child(note("Reading the connected providers", &look))
                        .test_support()
                        .into_any_element(),
                    UploadRemotes::Failed(e) => error_line("upload-error", e.clone(), &look)
                        .test_support()
                        .into_any_element(),
                    UploadRemotes::Ready(list) if list.is_empty() => note(
                        "No provider connected yet. Connect your cloud drive or NAS first.",
                        &look,
                    )
                    .id("upload-empty")
                    .test_support()
                    .into_any_element(),
                    UploadRemotes::Ready(list) => v_flex()
                        .id("upload-remotes")
                        .border_1()
                        .border_color(look.c(|p| p.border))
                        .rounded(size::RADIUS)
                        .children(list.iter().enumerate().map(|(ix, remote)| {
                            let stage = stage.clone();
                            let r = remote.clone();
                            h_flex()
                                .h(size::LANE)
                                .px(space::SM)
                                .gap(space::SM)
                                .when(ix > 0, |el| {
                                    el.border_t_1().border_color(look.c(|p| p.border))
                                })
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(text::BODY)
                                        .text_color(look.c(|p| p.text))
                                        .child(remote.label.clone()),
                                )
                                .child(
                                    Button::new(("upload-to", ix))
                                        .xsmall()
                                        .outline()
                                        .label("Upload")
                                        .tooltip(format!(
                                            "Upload the clip to the {} folder of {}",
                                            cloud::UPLOAD_FOLDER,
                                            remote.label
                                        ))
                                        .on_click(move |_, _, cx| {
                                            stage.update(cx, |this, cx| {
                                                this.start_upload(r.clone(), cx)
                                            });
                                        }),
                                )
                        }))
                        .test_support()
                        .into_any_element(),
                };
                let share = share_section(&stage, this.share_expiry, clip_bytes, &look);
                let open_settings = stage.clone();
                v_flex()
                    .id("upload-content")
                    .w(size::POPOVER_W)
                    .gap(space::SM)
                    .child(
                        div()
                            .text_size(text::BODY)
                            .text_color(look.c(|p| p.text))
                            .child("Upload to your cloud"),
                    )
                    .child(note(
                        format!(
                            "Revry copies the clip into the {} folder. The clip stays here too.",
                            cloud::UPLOAD_FOLDER
                        ),
                        &look,
                    ))
                    .when(trimmed, |el| {
                        el.child(note(
                            "Upload sends the whole clip, not the In and Out range. Save the \
                             trim first, then upload the new clip.",
                            &look,
                        ))
                    })
                    .child(list)
                    .child(
                        h_flex().child(
                            Button::new("connect-provider-link")
                                .xsmall()
                                .ghost()
                                .icon(IconName::Settings)
                                .label("Connect a provider")
                                .tooltip("Open Settings, Cloud and NAS")
                                .on_click(move |_, _, cx| {
                                    open_settings.update(cx, |this, cx| {
                                        this.upload_open = false;
                                        cx.emit(StageEvent::OpenCloud);
                                        cx.notify();
                                    });
                                }),
                        ),
                    )
                    .child(share)
                    .test_support()
            })
            .into_any_element()
    }
}

/// "Share a link": one row for each host, then the privacy note.
fn share_section(
    stage: &Entity<Stage>,
    expiry: Expiry,
    clip_bytes: u64,
    look: &Look,
) -> AnyElement {
    let lit = ShareHost::Litterbox(expiry);
    let host_row = |id: &'static str, host: ShareHost, detail: String| {
        let block = host.block(clip_bytes);
        let stage = stage.clone();
        h_flex()
            .gap(space::SM)
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .text_size(text::BODY)
                            .text_color(look.c(|p| p.text))
                            .child(host.name()),
                    )
                    .child(note(detail, look)),
            )
            .child(
                Button::new(id)
                    .xsmall()
                    .outline()
                    .label("Get link")
                    .tooltip(block.clone().unwrap_or_else(|| {
                        format!("Upload the clip to {} and copy the link", host.name())
                    }))
                    .disabled(block.is_some())
                    .on_click(move |_, _, cx| {
                        stage.update(cx, |this, cx| this.start_share(host, cx));
                    }),
            )
    };
    v_flex()
        .id("share-section")
        .gap(space::SM)
        .pt(space::SM)
        .border_t_1()
        .border_color(look.c(|p| p.border))
        .child(
            div()
                .text_size(text::BODY)
                .text_color(look.c(|p| p.text))
                .child("Share a link"),
        )
        .child(host_row(
            "share-litterbox",
            lit,
            format!("Temporary link, gone after {}.", expiry.label()),
        ))
        .child({
            let stage = stage.clone();
            segmented(
                "share-time",
                Expiry::ALL
                    .iter()
                    .map(|e| {
                        Segment::new(
                            e.label(),
                            format!("The link stops working after {}", e.label()),
                        )
                    })
                    .collect(),
                Expiry::ALL.iter().position(|e| *e == expiry),
                size::SEGMENT_W,
                look,
                move |ix, _, cx| {
                    stage.update(cx, |this, cx| {
                        this.share_expiry = Expiry::ALL[ix];
                        cx.notify();
                    });
                },
            )
        })
        .child(host_row(
            "share-catbox",
            ShareHost::Catbox,
            "Permanent link, anyone with the link can see it.".into(),
        ))
        .child(note(
            "The link is public. Anyone who gets it can watch the clip.",
            look,
        ))
        .test_support()
        .into_any_element()
}

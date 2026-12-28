//! Lookups: the services that the hub asks for what the library lacks, and how
//! much of the library has it. A count opens the albums or artists behind it.
//! Reading any of this asks no service anything.

use std::sync::Arc;

use gpui::{
    App, AppContext, Context, Div, Entity, InteractiveElement, IntoElement, ParentElement, Styled,
    Subscription, Task, Window, div, prelude::FluentBuilder, px,
};
use ritornel_client::Client;
use ritornel_contract::methods::{
    LibraryCoverage, LibraryCoverageSubjects, ProvidersListCall, ProvidersSetCall,
};
use ritornel_contract::{
    Coverage, CoverageCount, CoverageMeasure, CoverageParams, CoverageState, CoverageSubjects,
    CoverageSubjectsParams, NoParams, Patch, Provider, ProviderChange, ProviderList,
    ProviderOptionsChange, SecretString, SetBy, SetProvidersParams, Topic,
};

use super::act;
use super::controls::{
    actions, boxed, chosen, clickable, group, grow, heading, label_value, note, problem, push, row,
    sub, sub_wraps, switch_row, switch_row_with, text_field,
};
use super::model::{Busy, Group, Model, NO_LIBRARY_YET, Trouble, ask, key};
use super::words::{self, Clock};
use crate::input::{Field, FieldEvent};
use crate::net::Net;
use crate::theme;
use crate::words::thousands;

/// How many albums or artists a page of them has.
const PAGE: u32 = 10;

/// What the section shows, and the reads that keep it so while it is open.
pub(super) struct Lookups {
    pub(super) list: Option<ProviderList>,
    pub(super) coverage: Option<Coverage>,
    /// The measure opened, in place of the section.
    pub(super) behind: Option<Behind>,
    /// The provider whose token is being typed.
    pub(super) typing: Option<String>,
    pub(super) token: Entity<Field>,
    is_open: bool,
    following: Option<Arc<Net>>,
    pub(super) read: Option<Task<()>>,
    again: bool,
    _token: Subscription,
}

/// What is behind a measure's counts.
pub(super) struct Behind {
    measure: CoverageMeasure,
    state: Option<CoverageState>,
    /// Where each page after the first starts, as far as the one shown.
    cursors: Vec<String>,
    pub(super) page: Option<CoverageSubjects>,
    _read: Option<Task<()>>,
}

impl Lookups {
    pub(super) fn new(cx: &mut Context<Model>) -> Self {
        let token = cx.new(|cx| Field::new("Token", cx).secret());
        let typed = cx.subscribe(&token, |model: &mut Model, _, event, cx| match event {
            FieldEvent::Entered => model.save_token(cx),
            FieldEvent::Escaped => model.type_token(None, cx),
            FieldEvent::Changed(_) => cx.notify(),
            FieldEvent::Moved(_) => {}
        });
        Self {
            list: None,
            coverage: None,
            behind: None,
            typing: None,
            token,
            is_open: false,
            following: None,
            read: None,
            again: false,
            _token: typed,
        }
    }

    /// Forgets what a session that has ended said, and what was typed for it.
    pub(super) fn forget(&mut self, cx: &mut Context<Model>) {
        self.token.update(cx, |token, cx| token.clear_quiet(cx));
        (self.list, self.coverage) = (None, None);
        (self.behind, self.typing) = (None, None);
        (self.following, self.read) = (None, None);
    }
}

/// Settings windows share the app connection. Order topic changes even when
/// a window reopens before the previous unsubscribe has finished.
#[derive(Default)]
struct ProviderTopic(Option<tokio::task::JoinHandle<()>>);
impl gpui::Global for ProviderTopic {}

fn follow(net: &Net, open: bool, cx: &mut App) -> tokio::sync::oneshot::Receiver<()> {
    let topic = cx.default_global::<ProviderTopic>();
    let previous = topic.0.take();
    let client = net.client.clone();
    let (done, ready) = tokio::sync::oneshot::channel();
    topic.0 = Some(net.rt().spawn(async move {
        if let Some(previous) = previous {
            let _ = previous.await;
        }
        if open {
            let _ = client.subscribe(&[Topic::Providers]).await;
        } else {
            let _ = client.unsubscribe(&[Topic::Providers]).await;
        }
        let _ = done.send(());
    }));
    ready
}

async fn read_both(client: &Client) -> Result<(ProviderList, Coverage), ritornel_client::Error> {
    let everything = CoverageParams::default();
    tokio::try_join!(
        client.call::<ProvidersListCall>(&NoParams {}),
        client.call::<LibraryCoverage>(&everything),
    )
}

impl Model {
    pub(super) fn show_lookups(&mut self, open: bool, cx: &mut Context<Self>) {
        if self.lookups.is_open == open {
            return;
        }
        self.lookups.is_open = open;
        if open {
            self.read_lookups(cx);
        } else {
            self.lookups.behind = None;
            self.type_token(None, cx);
            self.stop_lookups(cx);
        }
    }

    pub(super) fn stop_lookups(&mut self, cx: &mut App) {
        self.lookups.read = None;
        self.lookups.again = false;
        if let Some(net) = self.lookups.following.take() {
            drop(follow(&net, false, cx));
        }
    }

    /// Subscribe before the first snapshot. Collapse hints during a read
    /// into one follow-up, even while the job reports every few files.
    pub(super) fn read_lookups(&mut self, cx: &mut Context<Self>) {
        if !self.lookups.is_open {
            return;
        }
        let Some(net) = self.server(cx) else { return };
        if !net.holds || !net.client.can::<ProvidersListCall>() {
            (self.lookups.list, self.lookups.coverage) = (None, None);
            self.stop_lookups(cx);
            return;
        }
        if self.lookups.read.is_some() {
            self.lookups.again = true;
            return;
        }
        self.lookups.again = false;
        let subscribed = self.lookups.following.is_none().then(|| {
            self.lookups.following = Some(net.clone());
            follow(&net, true, cx)
        });
        let client = net.client.clone();
        let read = net.rt().spawn(async move {
            if let Some(ready) = subscribed {
                let _ = ready.await;
            }
            read_both(&client).await
        });
        self.lookups.read = Some(cx.spawn(async move |model, cx| {
            let answer = read.await;
            let _ = model.update(cx, |model, cx| {
                if model.server(cx).is_none_or(|now| !now.same_session(&net)) {
                    return;
                }
                model.lookups.read = None;
                match answer {
                    // A read that began before a change is read again.
                    _ if model.lookups.again => {}
                    Ok(Ok((list, coverage))) => {
                        (model.lookups.list, model.lookups.coverage) = (Some(list), Some(coverage));
                        model.read_behind(cx);
                    }
                    Ok(Err(error)) if model.lookups.list.is_none() => {
                        let Trouble(said) = error.into();
                        model.problems.insert(Group::Lookups, said);
                    }
                    _ => {}
                }
                cx.notify();
                if model.lookups.again {
                    model.read_lookups(cx);
                }
            });
        }));
    }

    /// Changes what `change` names, of all of the services or of one.
    fn set_providers(
        &mut self,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut SetProvidersParams) + 'static,
    ) -> Task<bool> {
        self.doing(
            Busy::Lookups,
            Group::Lookups,
            cx,
            |net| async move {
                let mut params = SetProvidersParams {
                    command_id: key()?.into(),
                    enabled: None,
                    global_pause: None,
                    providers: Vec::new(),
                };
                change(&mut params);
                Ok(ask::<ProvidersSetCall>(&net, params).await?)
            },
            |model, set, cx| {
                model.lookups.list = Some(set.list);
                model.read_lookups(cx);
            },
        )
    }

    fn set_provider(&mut self, change: ProviderChange, cx: &mut Context<Self>) -> Task<bool> {
        self.set_providers(cx, |params| params.providers.push(change))
    }

    /// Opens the field for a provider's token, or closes it. What was typed goes.
    pub(super) fn type_token(&mut self, of: Option<String>, cx: &mut Context<Self>) {
        self.lookups.typing = of;
        self.lookups
            .token
            .update(cx, |token, cx| token.clear_quiet(cx));
        cx.notify();
    }

    pub(super) fn save_token(&mut self, cx: &mut Context<Self>) {
        let text = self.lookups.token.read(cx).text().trim().to_owned();
        if !text.is_empty() {
            self.set_token(Patch::Set(SecretString::new(text)), cx);
        }
    }

    fn set_token(&mut self, credential: Patch<SecretString>, cx: &mut Context<Self>) {
        let Some(key) = self.lookups.typing.clone() else {
            return;
        };
        if self.is_busy(Busy::Lookups) {
            return;
        }
        let change = ProviderChange {
            key,
            credential,
            ..ProviderChange::default()
        };
        let set = self.set_provider(change, cx);
        cx.spawn(async move |model, cx| {
            if set.await {
                let _ = model.update(cx, |model, cx| model.type_token(None, cx));
            }
        })
        .detach();
    }

    pub(super) fn open_measure(
        &mut self,
        measure: Option<CoverageMeasure>,
        cx: &mut Context<Self>,
    ) {
        self.lookups.behind = measure.map(|measure| Behind {
            measure,
            state: None,
            cursors: Vec::new(),
            page: None,
            _read: None,
        });
        self.problems.remove(&Group::Coverage);
        cx.notify();
    }

    pub(super) fn open_state(&mut self, state: CoverageState, cx: &mut Context<Self>) {
        if let Some(behind) = &mut self.lookups.behind {
            (behind.state, behind.page) = (Some(state), None);
            behind.cursors.clear();
            self.read_behind(cx);
            cx.notify();
        }
    }

    /// Goes a page on, or a page back.
    pub(super) fn turn_page(&mut self, on: bool, cx: &mut Context<Self>) {
        let Some(behind) = &mut self.lookups.behind else {
            return;
        };
        if on {
            let next = behind
                .page
                .as_ref()
                .and_then(|page| page.next_cursor.clone());
            behind.cursors.extend(next);
        } else {
            behind.cursors.pop();
        }
        self.read_behind(cx);
    }

    fn read_behind(&mut self, cx: &mut Context<Self>) {
        let Some(net) = self.server(cx) else { return };
        let Some(behind) = &mut self.lookups.behind else {
            return;
        };
        let Some(state) = behind.state.clone() else {
            return;
        };
        let params = CoverageSubjectsParams {
            scope: None,
            measure: behind.measure.clone(),
            state,
            provider: None,
            cursor: behind.cursors.last().cloned(),
            limit: Some(PAGE),
        };
        let read = ask::<LibraryCoverageSubjects>(&net, params);
        // A later read drops this one.
        behind._read = Some(cx.spawn(async move |model, cx| {
            let found = read.await;
            let _ = model.update(cx, |model, cx| {
                match (found, &mut model.lookups.behind) {
                    (Ok(page), Some(behind)) => {
                        behind.page = Some(page);
                        model.problems.remove(&Group::Coverage);
                    }
                    (Err(error), _) => {
                        let Trouble(said) = error.into();
                        model.problems.insert(Group::Coverage, said);
                    }
                    _ => {}
                }
                cx.notify();
            });
        }));
    }
}

pub(super) fn render(
    model: &Model,
    entity: &Entity<Model>,
    clock: &Clock,
    window: &Window,
    cx: &App,
) -> impl IntoElement {
    let base = div().id("lookups").flex().flex_col();
    let lookups = &model.lookups;
    let problem_of = |of| model.problems.get(&of).cloned().map(problem);
    let (Some(list), Some(coverage)) = (&lookups.list, &lookups.coverage) else {
        let has_library = model.server(cx).is_none_or(|net| net.holds);
        let failed = problem_of(Group::Lookups);
        let said = match (has_library, failed.is_some()) {
            (false, _) => NO_LIBRARY_YET,
            (true, true) => "Lookups could not be read",
            (true, false) => "Reading…",
        };
        return base
            .child(div().text_color(theme::dim()).child(said))
            .children(failed);
    };
    if let Some(behind) = &lookups.behind {
        return base
            .child(render_behind(behind, coverage, entity, clock))
            .children(problem_of(Group::Coverage));
    }

    let may_set = model
        .server(cx)
        .is_some_and(|net| net.client.can::<ProvidersSetCall>())
        && !model.is_busy(Busy::Lookups);
    let active = window.is_window_active();
    let (is_on, is_paused) = (list.enabled.value, list.global_pause);
    let pause = push(
        "pause-lookups",
        if is_paused { "Resume" } else { "Pause" },
        may_set,
        act(entity, move |model, _, cx| {
            let set = move |params: &mut SetProvidersParams| params.global_pause = Some(!is_paused);
            model.set_providers(cx, set).detach();
        }),
    );
    let said = [
        is_paused.then(|| "Paused".to_owned()),
        words::set_by(&list.enabled.set_by),
    ];
    let mut rows = vec![switch_row_with(
        "lookups-on",
        grow()
            .child("Online lookups")
            .children(joined(said).map(sub)),
        Some(pause.into_any_element()),
        is_on,
        may_set && list.enabled.set_by.is_mutable(),
        active,
        act(entity, move |model, _, cx| {
            let set = move |params: &mut SetProvidersParams| params.enabled = Some(!is_on);
            model.set_providers(cx, set).detach();
        }),
    )];
    // Last.fm has a section of its own.
    for of in list.providers.iter().filter(|of| of.key != "lastfm") {
        rows.push(provider(of, may_set, active, entity, clock));
        if lookups.typing.as_ref() == Some(&of.key) {
            rows.push(token_form(of, lookups, may_set, entity, window, cx));
        }
        rows.extend(by_names(of, may_set, active, entity));
    }
    let services = group(true)
        .child(heading("Services"))
        .child(boxed(rows))
        .children(problem_of(Group::Lookups))
        .children(
            model
                .server(cx)
                .filter(|net| net.is_satellite())
                .map(|net| note(format!("{}.", words::managed_on_hub(net.hub_name())))),
        )
        .child(note(
            "Services receive IDs, track lengths, album titles and artist names. \
             File names and paths stay on the server.",
        ));

    let rows = coverage.measures.iter().map(|of| {
        let measure = of.measure.clone();
        let counts = format!(
            "{} of {}",
            thousands(of.covered.into()),
            thousands(of.total.into())
        );
        let id = gpui::SharedString::from(format!("coverage-{}", measure.as_str()));
        let left = words::left(of, clock);
        clickable(
            row()
                .child(
                    grow()
                        .child(words::measure(&measure))
                        .children(left.map(sub)),
                )
                .child(div().text_color(theme::dim()).child(counts)),
            id,
            act(entity, move |model, _, cx| {
                model.open_measure(Some(measure.clone()), cx);
            }),
        )
    });
    let covered = group(false)
        .child(heading("Coverage"))
        .child(boxed(rows.collect()))
        .when(coverage.provisional, |group| {
            group.child(note("Counts change until the scan is done."))
        });
    base.child(services).child(covered)
}

fn joined(said: impl IntoIterator<Item = Option<String>>) -> Option<String> {
    let said: Vec<String> = said.into_iter().flatten().collect();
    (!said.is_empty()).then(|| said.join(" · "))
}

fn provider(
    of: &Provider,
    may_set: bool,
    active: bool,
    entity: &Entity<Model>,
    clock: &Clock,
) -> Div {
    let change = ProviderChange {
        key: of.key.clone(),
        ..ProviderChange::default()
    };
    let is_paused = of.pause;
    let pause = ProviderChange {
        pause: Some(!is_paused),
        ..change.clone()
    };
    // There is nothing to pause of one that is off.
    let pause = (is_paused || of.on.value).then(|| {
        push(
            gpui::SharedString::from(format!("pause-{}", of.key)),
            if is_paused { "Resume" } else { "Pause" },
            may_set,
            act(entity, move |model, _, cx| {
                model.set_provider(pause.clone(), cx).detach();
            }),
        )
    });
    let token = of.credential.as_ref().map(|held| {
        let key = of.key.clone();
        push(
            gpui::SharedString::from(format!("token-{key}")),
            "Token…",
            may_set && held.set_by.is_mutable(),
            act(entity, move |model, window, cx| {
                model.type_token(Some(key.clone()), cx);
                let field = model.lookups.token.clone();
                field.update(cx, |field, cx| field.focus_all(window, cx));
            }),
        )
    });
    let has_actions = token.is_some() || pause.is_some();
    let on = ProviderChange {
        on: Some(!of.on.value),
        ..change
    };
    switch_row_with(
        gpui::SharedString::from(format!("provider-{}", of.key)),
        grow()
            .child(of.name.clone())
            .child(sub_wraps(words::provider(of, clock))),
        has_actions.then(|| actions().children(token).children(pause).into_any_element()),
        of.on.value,
        may_set && of.on.set_by.is_mutable(),
        active,
        act(entity, move |model, _, cx| {
            model.set_provider(on.clone(), cx).detach();
        }),
    )
}

/// Whether a provider is searched by names, where that can be chosen.
fn by_names(of: &Provider, may_set: bool, active: bool, entity: &Entity<Model>) -> Option<Div> {
    let option = of.options.search_by_names.as_ref()?;
    let change = ProviderChange {
        key: of.key.clone(),
        options: Some(ProviderOptionsChange {
            search_by_names: Some(!option.value),
        }),
        ..ProviderChange::default()
    };
    let label = format!("Search {} by artist and title", of.name);
    Some(switch_row(
        gpui::SharedString::from(format!("names-{}", of.key)),
        grow()
            .child(label)
            .children(words::set_by(&option.set_by).map(sub)),
        option.value,
        may_set && option.set_by.is_mutable(),
        active,
        act(entity, move |model, _, cx| {
            model.set_provider(change.clone(), cx).detach();
        }),
    ))
}

fn token_form(
    of: &Provider,
    lookups: &Lookups,
    may_set: bool,
    entity: &Entity<Model>,
    window: &Window,
    cx: &App,
) -> Div {
    let token = lookups.token.read(cx);
    let is_typed = !token.text().trim().is_empty();
    let held = of.credential.as_ref();
    row()
        .child(text_field(&lookups.token, 260., token.focused(window)))
        .child(div().flex_1())
        .child(
            actions()
                .when(
                    held.is_some_and(|held| held.set_by == SetBy::Call),
                    |form| {
                        form.child(push(
                            "remove-token",
                            "Remove",
                            may_set,
                            act(entity, |model, _, cx| model.set_token(Patch::Clear, cx)),
                        ))
                    },
                )
                .child(push(
                    "cancel-token",
                    "Cancel",
                    true,
                    act(entity, |model, _, cx| model.type_token(None, cx)),
                ))
                .child(push(
                    "save-token",
                    "Save",
                    may_set && is_typed,
                    act(entity, |model, _, cx| model.save_token(cx)),
                )),
        )
}

/// The counts of one measure, and the albums or artists of the one chosen.
fn render_behind(
    behind: &Behind,
    coverage: &Coverage,
    entity: &Entity<Model>,
    clock: &Clock,
) -> Div {
    let of = coverage
        .measures
        .iter()
        .find(|of| of.measure == behind.measure);
    let states = of.map(|of| &*of.states).unwrap_or_default();
    let mut rows: Vec<Div> = states
        .iter()
        .map(|CoverageCount { state, count }| {
            let is_chosen = behind.state.as_ref() == Some(state);
            let id = gpui::SharedString::from(format!("state-{}", state.as_str()));
            let state = state.clone();
            clickable(
                label_value(
                    words::state(&state, &behind.measure),
                    thousands((*count).into()),
                )
                .when(is_chosen, |row| row.bg(chosen())),
                id,
                act(entity, move |model, _, cx| {
                    model.open_state(state.clone(), cx)
                }),
            )
        })
        .collect();
    if rows.is_empty() {
        rows.push(row().text_color(theme::dim()).child("Nothing to count yet"));
    }
    let back = push(
        "coverage-back",
        "Back",
        true,
        act(entity, |model, _, cx| model.open_measure(None, cx)),
    );
    let counts = group(true)
        .child(
            div()
                .flex()
                .items_center()
                .mb(px(6.))
                .child(heading(words::measure(&behind.measure)).flex_1().mb_0())
                .child(back),
        )
        .child(boxed(rows));
    let Some(page) = &behind.page else {
        return counts;
    };
    let mut rows: Vec<Div> = page
        .subjects
        .iter()
        .map(|of| {
            let failure = of.failure.as_ref().map(|of| words::failure(of, clock));
            row().child(
                grow()
                    .child(div().truncate().child(of.title.clone()))
                    .children(of.artist.clone().map(sub))
                    .children(failure.map(sub_wraps)),
            )
        })
        .collect();
    let (has_previous, has_next) = (!behind.cursors.is_empty(), page.next_cursor.is_some());
    if rows.is_empty() {
        rows.push(row().text_color(theme::dim()).child("None"));
    }
    if has_previous || has_next {
        rows.push(
            row().child(grow()).child(
                actions()
                    .child(push(
                        "previous-page",
                        "Previous",
                        has_previous,
                        act(entity, |model, _, cx| model.turn_page(false, cx)),
                    ))
                    .child(push(
                        "next-page",
                        "Next",
                        has_next,
                        act(entity, |model, _, cx| model.turn_page(true, cx)),
                    )),
            ),
        );
    }
    counts.child(div().mt(px(12.)).child(boxed(rows)))
}

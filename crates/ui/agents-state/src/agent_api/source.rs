use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use app_base::orgs::Org;
use chatsvc::{
    Attendee, Calendar, CalendarEvent, NewEvent, Repeat, ResponseType, ShowAs, Transcripts,
    apply_event_details, strip_html, truncate_preview,
};
use chrono::{DateTime, Utc};
use futures_util::{StreamExt as _, stream};
use mcp::{
    BusySlot, CreatedMeeting, EncodedImage, Meeting, MeetingAttendee, MeetingDraft, MessageExtras,
    OrgInfo, PersonAvailability, SourceError, SourceFuture, TeamsSource, Transcript,
    TranscriptTurn,
};
use serde_json::Value;
use store::{MessageRecord, SavedRecording, Store};
use teams_core::CoreEvent;

use super::extras::{image_kind, message_extras};
use super::image_scale::downscale;
use crate::backend::Engine;

/// Meeting details asked for at the same time: a busy two months can hold hundreds.
const DETAIL_REQUESTS: usize = 6;
const IMAGE_WAIT: Duration = Duration::from_secs(10);
const GUEST_ORG_NO_CALENDAR: &str = "a guest org has no calendar in rusty-teams, use the home org";
const ORG_NOT_OPEN: &str = "this org is not open in rusty-teams";

/// The orgs agents can reach: the home org from the start, a guest org once it was shown.
pub struct AppSource {
    orgs: Mutex<Orgs>,
}

#[derive(Default)]
struct Orgs {
    /// The account's orgs as the home org lists them, home included.
    list: Vec<Org>,
    loaded: Vec<LoadedOrg>,
}

struct LoadedOrg {
    /// `None` for the home org.
    id: Option<String>,
    store: Arc<Store>,
    engine: Option<Arc<Engine>>,
    bridge: Bridge,
}

/// The org's message bridge tasks; they hold its engine, so they stop when the org closes.
#[derive(Default)]
struct Bridge(Vec<tokio::task::AbortHandle>);

impl Drop for Bridge {
    fn drop(&mut self) {
        for task in &self.0 {
            task.abort();
        }
    }
}

impl AppSource {
    pub fn new(home: Arc<Store>) -> Self {
        AppSource {
            orgs: Mutex::new(Orgs {
                list: Vec::new(),
                loaded: vec![LoadedOrg {
                    id: None,
                    store: home,
                    engine: None,
                    bridge: Bridge::default(),
                }],
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Orgs> {
        self.orgs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn set_org_list(&self, list: Vec<Org>) {
        self.lock().list = list;
    }

    pub fn add_org(&self, org: &str, store: Arc<Store>) {
        let mut orgs = self.lock();
        orgs.loaded
            .retain(|loaded| loaded.id.as_deref() != Some(org));
        orgs.loaded.push(LoadedOrg {
            id: Some(org.to_owned()),
            store,
            engine: None,
            bridge: Bridge::default(),
        });
    }

    pub fn remove_org(&self, org: &str) {
        self.lock()
            .loaded
            .retain(|loaded| loaded.id.as_deref() != Some(org));
    }

    /// The engine of each org: true for its first one, which gets the message bridge.
    pub fn set_engine(&self, org: Option<&str>, engine: Arc<Engine>) -> bool {
        let mut orgs = self.lock();
        let Some(loaded) = orgs
            .loaded
            .iter_mut()
            .find(|loaded| loaded.id.as_deref() == org)
        else {
            return false;
        };
        loaded.engine.replace(engine).is_none()
    }

    /// Ties the bridge tasks to the org: they stop when it closes, or now if it already did.
    pub fn keep_bridge(&self, org: Option<&str>, tasks: Vec<tokio::task::AbortHandle>) {
        let tasks = Bridge(tasks);
        if let Some(loaded) = self
            .lock()
            .loaded
            .iter_mut()
            .find(|loaded| loaded.id.as_deref() == org)
        {
            loaded.bridge = tasks;
        }
    }

    /// The org's cache, else the home org's.
    pub fn store_or_home(&self, org: Option<&str>) -> Arc<Store> {
        let orgs = self.lock();
        orgs.loaded
            .iter()
            .find(|loaded| loaded.id.as_deref() == org)
            .unwrap_or(&orgs.loaded[0])
            .store
            .clone()
    }

    fn engine(&self, org: Option<&str>) -> Result<Arc<Engine>, SourceError> {
        self.lock()
            .loaded
            .iter()
            .find(|loaded| loaded.id.as_deref() == org)
            .and_then(|loaded| loaded.engine.clone())
            .ok_or(SourceError::NotConnected)
    }

    /// The Outlook calendar of the org. A guest has no mailbox there, so a guest org has none.
    fn calendar_api(&self, org: Option<&str>) -> Result<Calendar, SourceError> {
        let engine = self.engine(org)?;
        let session = engine.remote().session();
        if session.tenant().is_some() {
            return Err(SourceError::Failed(GUEST_ORG_NO_CALENDAR.to_owned()));
        }
        Ok(Calendar::new(session))
    }
}

impl TeamsSource for AppSource {
    fn orgs(&self) -> Vec<OrgInfo> {
        let orgs = self.lock();
        let home = orgs.list.iter().find(|org| !org.guest);
        let home = OrgInfo {
            id: home.map(|org| org.id.clone()).unwrap_or_default(),
            name: home.map(|org| org.name.clone()).unwrap_or_default(),
            home: true,
            loaded: true,
        };
        let guests = orgs.list.iter().filter(|org| org.guest).map(|org| OrgInfo {
            id: org.id.clone(),
            name: org.name.clone(),
            home: false,
            loaded: orgs
                .loaded
                .iter()
                .any(|loaded| loaded.id.as_deref() == Some(org.id.as_str())),
        });
        std::iter::once(home).chain(guests).collect()
    }

    fn store(&self, org: Option<&str>) -> Result<Arc<Store>, SourceError> {
        self.lock()
            .loaded
            .iter()
            .find(|loaded| loaded.id.as_deref() == org)
            .map(|loaded| loaded.store.clone())
            .ok_or_else(|| SourceError::Failed(ORG_NOT_OPEN.to_owned()))
    }

    fn me_id(&self, org: Option<&str>) -> Option<String> {
        let store = self.store(org).ok()?;
        crate::data::me(&store).map(|person| person.user_id)
    }

    fn message_extras(
        &self,
        org: Option<&str>,
        message: &MessageRecord,
        my_user_id: Option<&str>,
    ) -> MessageExtras {
        let mut extras = message_extras(message, my_user_id);
        let unnamed: Vec<String> = extras
            .forwarded
            .iter()
            .filter(|forward| forward.sender.is_none())
            .filter_map(|forward| forward.sender_id.clone())
            .collect();
        let names = crate::people::stored_names(&self.store_or_home(org), &unnamed);
        for forward in &mut extras.forwarded {
            if forward.sender.is_none() {
                forward.sender = forward
                    .sender_id
                    .as_ref()
                    .and_then(|sender_id| names.get(sender_id).cloned());
            }
        }
        extras
    }

    fn image_dimensions(&self, bytes: &[u8]) -> Option<(u32, u32)> {
        crate::inline_image::dimensions_of(bytes)
    }

    fn rendered_text(&self, markdown: &str) -> String {
        teams_core::Draft::from_markdown(markdown).text().to_owned()
    }

    fn plain_mention_spans(
        &self,
        markdown: &str,
        names: &[String],
        ignore_case: bool,
    ) -> Vec<Vec<std::ops::Range<usize>>> {
        let draft = teams_core::Draft::from_markdown(markdown);
        names
            .iter()
            .map(|name| teams_core::plain_mention_spans(&draft, name, ignore_case))
            .collect()
    }

    fn reaction_supported(&self, emoji: &str) -> bool {
        chatsvc::emotion_key(emoji).is_some()
    }

    fn image<'a>(
        &'a self,
        org: Option<&'a str>,
        message: &'a MessageRecord,
        image_id: &'a str,
        max_edge: u32,
    ) -> SourceFuture<'a, EncodedImage> {
        Box::pin(async move {
            let engine = self.engine(org)?;
            let image = teams_core::images(message)
                .into_iter()
                .find(|image| image.id == image_id)
                .ok_or_else(|| SourceError::Failed(format!("unknown image_id {image_id}")))?;
            let mut events = engine.subscribe();
            if engine.image(image.key()).is_none() {
                engine.fetch_image(&image).await.map_err(|error| {
                    SourceError::Failed(format!("image could not be fetched: {error}"))
                })?;
            }
            let stored = match engine.image(image.key()) {
                Some(stored) => stored,
                None => {
                    wait_for_image(&mut events, image.key()).await;
                    if engine.image(image.key()).is_none() {
                        engine.fetch_image(&image).await.map_err(|error| {
                            SourceError::Failed(format!("image could not be fetched: {error}"))
                        })?;
                    }
                    engine.image(image.key()).ok_or_else(|| {
                        SourceError::Failed("the image is still loading, try again".to_owned())
                    })?
                }
            };
            let kind = image.kind();
            let scaled = tokio::task::spawn_blocking(move || downscale(&stored.bytes, max_edge))
                .await
                .map_err(|error| SourceError::Failed(error.to_string()))?
                .map_err(SourceError::Failed)?;
            Ok(EncodedImage {
                bytes: scaled.bytes,
                mime_type: scaled.mime_type.to_owned(),
                kind: image_kind(kind),
                alt: image.alt,
                width: scaled.width,
                height: scaled.height,
            })
        })
    }

    fn refresh_recent<'a>(
        &'a self,
        org: Option<&'a str>,
        conversation_ids: Vec<String>,
    ) -> SourceFuture<'a, ()> {
        Box::pin(async move {
            let engine = self.engine(org)?;
            for conversation_id in conversation_ids {
                let _ = engine.fetch_newer(&conversation_id).await;
            }
            Ok(())
        })
    }

    fn calendar<'a>(
        &'a self,
        org: Option<&'a str>,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        include_details: bool,
    ) -> SourceFuture<'a, Vec<Meeting>> {
        Box::pin(async move {
            let calendar = self.calendar_api(org)?;
            let mut events = calendar
                .calendar_view(start, end)
                .await
                .map_err(|error| SourceError::Failed(error.to_string()))?;
            if include_details {
                // Cancelled events also get details: a list payload can omit the iCal UID that
                // a sync needs to match the deletion.
                events = stream::iter(events)
                    .map(|mut event| async {
                        if let Ok(details) = calendar
                            .event_details(&event.object_id, event.ical_uid.as_deref())
                            .await
                        {
                            apply_event_details(&mut event, &details);
                        }
                        event
                    })
                    .buffered(DETAIL_REQUESTS)
                    .collect()
                    .await;
                let agendas: HashMap<String, Value> = stream::iter(masters_with_agenda(&events))
                    .map(|master| async {
                        let details = calendar.event_details(&master, None).await.ok()?;
                        Some((master, agenda_only(&details)))
                    })
                    .buffered(DETAIL_REQUESTS)
                    .filter_map(|agenda| async { agenda })
                    .collect()
                    .await;
                for event in events.iter_mut().filter(|event| event.body_html.is_none()) {
                    if let Some(agenda) = event
                        .series_master_id
                        .as_ref()
                        .and_then(|master| agendas.get(master))
                    {
                        apply_event_details(event, agenda);
                    }
                }
            } else {
                events.retain(|event| !event.cancelled);
            }
            Ok(events
                .into_iter()
                .map(|event| meeting_from_event(event, include_details))
                .collect())
        })
    }

    fn availability<'a>(
        &'a self,
        org: Option<&'a str>,
        emails: Vec<String>,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> SourceFuture<'a, Vec<PersonAvailability>> {
        Box::pin(async move {
            let schedules = self
                .calendar_api(org)?
                .schedules(&emails, start, end)
                .await
                .map_err(|error| SourceError::Failed(error.to_string()))?;
            Ok(schedules
                .into_iter()
                .map(|schedule| PersonAvailability {
                    email: schedule.email,
                    busy: schedule
                        .busy
                        .into_iter()
                        .map(|slot| BusySlot {
                            start: slot.start,
                            end: slot.end,
                            status: slot.status,
                        })
                        .collect(),
                    error: schedule.error,
                })
                .collect())
        })
    }

    fn create_meeting<'a>(
        &'a self,
        org: Option<&'a str>,
        draft: MeetingDraft,
    ) -> SourceFuture<'a, CreatedMeeting> {
        Box::pin(async move {
            let calendar = self.calendar_api(org)?;
            let engine = self.engine(org)?;
            let mut names = Vec::with_capacity(draft.attendees.len());
            for address in &draft.attendees {
                let users = engine.search_people(address).await.unwrap_or_default();
                names.push(users.into_iter().find_map(|user| user.display_name));
            }
            let created = calendar
                .create_event(&new_event(draft, names))
                .await
                .map_err(|error| SourceError::Failed(error.to_string()))?;
            Ok(CreatedMeeting {
                join_url: created.join_url,
            })
        })
    }

    fn transcript<'a>(
        &'a self,
        org: Option<&'a str>,
        meeting_chat_id: &'a str,
    ) -> SourceFuture<'a, Transcript> {
        Box::pin(async move {
            let engine = self.engine(org)?;
            let transcript = Transcripts::new(engine.remote().session())
                .for_meeting_chat(meeting_chat_id)
                .await
                .map_err(|error| SourceError::Failed(error.to_string()))?;
            Ok(meeting_transcript(transcript))
        })
    }

    fn recording_transcript<'a>(
        &'a self,
        org: Option<&'a str>,
        meeting_chat_id: &'a str,
        recording: SavedRecording,
    ) -> SourceFuture<'a, Transcript> {
        Box::pin(async move {
            let engine = self.engine(org)?;
            let transcript = Transcripts::new(engine.remote().session())
                .for_chat_recording(meeting_chat_id, &recording.message_id)
                .await
                .map_err(|error| SourceError::Failed(error.to_string()))?;
            Ok(meeting_transcript(transcript))
        })
    }
}

fn meeting_transcript(transcript: chatsvc::MeetingTranscript) -> Transcript {
    Transcript {
        recording_url: Some(transcript.recording_url),
        recording_name: transcript.recording_name,
        created_at: transcript.created_at,
        turns: transcript_turns(transcript.turns),
    }
}

fn transcript_turns(turns: Vec<chatsvc::TranscriptTurn>) -> Vec<TranscriptTurn> {
    turns
        .into_iter()
        .map(|turn| TranscriptTurn {
            speaker: turn.speaker,
            start_seconds: turn.start_seconds,
            end_seconds: turn.end_seconds,
            text: turn.text,
        })
        .collect()
}

async fn wait_for_image(events: &mut tokio::sync::broadcast::Receiver<CoreEvent>, key: &str) {
    let _ = tokio::time::timeout(IMAGE_WAIT, async {
        loop {
            match events.recv().await {
                Ok(CoreEvent::ImagesChanged { keys }) if keys.iter().any(|known| known == key) => {
                    return;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                _ => {}
            }
        }
    })
    .await;
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use mcp::TeamsSource;
    use store::Store;

    use super::{AppSource, CalendarEvent, apply_event_details, meeting_from_event, new_event};

    #[test]
    fn an_occurrence_takes_only_the_agenda_of_its_series() {
        let mut occurrence = CalendarEvent {
            series_master_id: Some("master".to_owned()),
            cancelled: true,
            ..CalendarEvent::default()
        };
        let with_agenda = CalendarEvent {
            body_html: Some("<p>Own</p>".to_owned()),
            ..occurrence.clone()
        };
        let masters = super::masters_with_agenda(&[occurrence.clone(), with_agenda.clone()]);
        assert_eq!(masters.len(), 1);
        assert!(super::masters_with_agenda(&[with_agenda]).is_empty());
        let master = serde_json::json!({
            "body": {"contentType": "html", "content": "<p>Agenda</p>"},
            "isCancelled": false,
            "location": {"displayName": "Other room"},
        });
        apply_event_details(&mut occurrence, &super::agenda_only(&master));
        assert_eq!(occurrence.body_html.as_deref(), Some("<p>Agenda</p>"));
        assert!(occurrence.cancelled && occurrence.location.is_none());
    }

    #[test]
    fn invitees_carry_their_name_or_fall_back_to_the_address() {
        let now = chrono::Utc::now();
        let draft = mcp::MeetingDraft {
            subject: "Sync".to_owned(),
            start: now,
            end: now,
            attendees: vec!["anna@example.com".to_owned(), "ext@example.org".to_owned()],
            description: String::new(),
        };
        let event = new_event(draft, vec![Some("Anna Berg".to_owned()), None]);
        let names: Vec<_> = event
            .attendees
            .iter()
            .map(|attendee| attendee.name.as_str())
            .collect();
        assert_eq!(names, ["Anna Berg", "ext@example.org"]);
    }

    fn source() -> AppSource {
        AppSource::new(Arc::new(Store::open_in_memory().unwrap()))
    }

    fn spans(markdown: &str, name: &str, ignore_case: bool) -> usize {
        source()
            .plain_mention_spans(markdown, &[name.to_owned()], ignore_case)
            .remove(0)
            .len()
    }

    #[test]
    fn mention_spans_follow_the_real_plain_text_rule() {
        assert_eq!(spans("**hi @Ada** and `@Bo`", "Ada", false), 1);
        assert_eq!(spans("**hi @Ada** and `@Bo`", "Bo", false), 0);
        assert_eq!(spans("@Ada hi", "Ada", false), 1);
        assert_eq!(spans("@ada hi", "Ada", true), 1);
        assert_eq!(spans("@ada hi", "Ada", false), 0);
        assert_eq!(spans("[x](https://e.com/@Ada) ops@Ada", "Ada", false), 0);
        let both = source().plain_mention_spans(
            "@Ada and @Bo",
            &["Ada".to_owned(), "Bo".to_owned()],
            false,
        );
        assert_eq!(both, [vec![0..4], vec![9..12]]);
    }

    #[test]
    fn meeting_details_keep_the_whole_description_and_series_master() {
        let mut event = chatsvc::CalendarEvent {
            object_id: "event-1".into(),
            subject: "Standup".into(),
            body_html: Some(format!("<p>{}</p>", "agenda ".repeat(50))),
            body_preview: Some("short preview".into()),
            ical_uid: Some("uid-1".into()),
            is_series_master: true,
            cancelled: true,
            ..chatsvc::CalendarEvent::default()
        };
        event.attendees.push(chatsvc::EventAttendee {
            name: "Ada".into(),
            address: Some("ada@example.com".into()),
            response: chatsvc::ResponseType::Accepted,
            required: true,
        });
        let detailed = meeting_from_event(event.clone(), true);
        let description = detailed.description.expect("description");
        assert!(description.starts_with("agenda agenda"));
        assert!(description.chars().count() > 200);
        assert_eq!(detailed.id.as_deref(), Some("event-1"));
        assert_eq!(detailed.ical_uid.as_deref(), Some("uid-1"));
        assert_eq!(detailed.is_series_master, Some(true));
        assert_eq!(detailed.cancelled, Some(true));
        assert_eq!(detailed.attendees.len(), 1);
        assert_eq!(detailed.attendees[0].response, "accepted");
        let bare = meeting_from_event(event, false);
        assert_eq!(bare.description, None);
        assert_eq!(bare.id, None);
        assert_eq!(bare.is_series_master, None);
        assert_eq!(bare.cancelled, None);
        assert!(bare.attendees.is_empty());
    }

    #[test]
    fn each_org_has_its_own_cache_and_a_guest_counts_once_it_is_open() {
        let org = |id: &str, name: &str, guest: bool| app_base::orgs::Org {
            id: id.to_owned(),
            name: name.to_owned(),
            guest,
            member: false,
        };
        let home = Arc::new(Store::open_in_memory().unwrap());
        let guest = Arc::new(Store::open_in_memory().unwrap());
        guest
            .upsert_chats(&[store::ChatRecord {
                id: "19:g@thread.v2".to_owned(),
                ..store::ChatRecord::default()
            }])
            .unwrap();
        let source = AppSource::new(home.clone());
        source.set_org_list(vec![
            org("home-id", "Home", false),
            org("guest-id", "Guest", true),
        ]);
        let orgs = source.orgs();
        assert_eq!((orgs[0].id.as_str(), orgs[0].home), ("home-id", true));
        assert_eq!((orgs[1].id.as_str(), orgs[1].loaded), ("guest-id", false));
        assert!(source.store(Some("guest-id")).is_err());

        source.add_org("guest-id", guest.clone());
        assert!(source.orgs()[1].loaded);
        assert!(Arc::ptr_eq(
            &source.store(Some("guest-id")).unwrap(),
            &guest
        ));
        assert!(Arc::ptr_eq(&source.store(None).unwrap(), &home));
        source.remove_org("guest-id");
        assert!(!source.orgs()[1].loaded);
    }

    #[test]
    fn closing_a_guest_org_stops_its_message_bridge() {
        let source = AppSource::new(Arc::new(Store::open_in_memory().unwrap()));
        let bridge = || crate::runtime::spawn_abortable(std::future::pending::<()>()).1;
        let stopped = |task: &tokio::task::AbortHandle| {
            (0..100).any(|_| {
                std::thread::sleep(std::time::Duration::from_millis(5));
                task.is_finished()
            })
        };
        source.add_org("guest-id", Arc::new(Store::open_in_memory().unwrap()));
        let (first, home) = (bridge(), bridge());
        source.keep_bridge(Some("guest-id"), vec![first.clone()]);
        source.keep_bridge(None, vec![home.clone()]);
        source.add_org("guest-id", Arc::new(Store::open_in_memory().unwrap()));
        assert!(stopped(&first), "reopening starts over");
        let second = bridge();
        source.keep_bridge(Some("guest-id"), vec![second.clone()]);
        source.remove_org("guest-id");
        assert!(stopped(&second));
        let late = bridge();
        source.keep_bridge(Some("guest-id"), vec![late.clone()]);
        assert!(stopped(&late), "an org closed meanwhile gets no bridge");
        assert!(!home.is_finished());
    }

    #[test]
    fn the_other_trait_methods_do_real_work() {
        let source = source();
        assert_eq!(source.rendered_text("**bold** @Ada"), "bold @Ada");
        assert!(source.reaction_supported("\u{1F44D}"));
        assert!(!source.reaction_supported("not an emoji"));
        let mut png = Vec::new();
        image::RgbaImage::new(3, 2)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        assert_eq!(source.image_dimensions(&png), Some((3, 2)));
        assert_eq!(source.image_dimensions(b"nope"), None);
    }
}

/// The series whose agenda is missing on an occurrence, as Outlook often sends those empty.
fn masters_with_agenda(events: &[CalendarEvent]) -> HashSet<String> {
    events
        .iter()
        .filter(|event| event.body_html.is_none())
        .filter_map(|event| event.series_master_id.clone())
        .collect()
}

/// Only the agenda of the series: its time, answers and cancellation are not the occurrence's.
fn agenda_only(details: &Value) -> Value {
    ["body", "bodyContent", "bodyContentType", "bodyPreview"]
        .into_iter()
        .filter_map(|key| Some((key.to_owned(), details.get(key)?.clone())))
        .collect::<serde_json::Map<_, _>>()
        .into()
}

fn meeting_from_event(event: CalendarEvent, include_details: bool) -> Meeting {
    let description = if include_details {
        event
            .body_html
            .as_deref()
            .map(strip_html)
            .filter(|text| !text.is_empty())
            .map(|text| truncate_preview(&text))
            .or_else(|| event.body_preview.clone())
    } else {
        None
    };
    let attendees = if include_details {
        event
            .attendees
            .iter()
            .map(|attendee| MeetingAttendee {
                name: attendee.name.clone(),
                address: attendee.address.clone(),
                response: attendee_response(attendee.response).to_owned(),
                required: attendee.required,
            })
            .collect()
    } else {
        Vec::new()
    };
    Meeting {
        title: event.subject,
        start: event.start,
        end: event.end,
        all_day: event.all_day,
        organizer: event.organizer_name,
        join_url: event.join_url,
        meeting_chat_id: event.thread_id,
        has_transcript: None,
        recording_id: None,
        id: include_details.then_some(event.object_id),
        ical_uid: include_details.then_some(event.ical_uid).flatten(),
        event_type: include_details.then_some(event.event_type).flatten(),
        series: include_details.then_some(event.series),
        series_master_id: include_details.then_some(event.series_master_id).flatten(),
        is_series_master: include_details.then_some(event.is_series_master),
        cancelled: include_details.then_some(event.cancelled),
        last_modified: include_details.then_some(event.last_modified).flatten(),
        time_zone: include_details.then_some(event.time_zone).flatten(),
        show_as: include_details.then(|| event.show_as.graph_value().to_owned()),
        sensitivity: include_details.then_some(event.sensitivity).flatten(),
        location: include_details.then_some(event.location).flatten(),
        description,
        attendees,
    }
}

fn attendee_response(response: ResponseType) -> &'static str {
    match response {
        ResponseType::Organizer => "organizer",
        ResponseType::Accepted => "accepted",
        ResponseType::Tentative => "tentative",
        ResponseType::Declined => "declined",
        ResponseType::NotResponded => "none",
    }
}

fn new_event(draft: MeetingDraft, names: Vec<Option<String>>) -> NewEvent {
    NewEvent {
        subject: draft.subject,
        start: draft.start,
        end: draft.end,
        local_start: draft.start.naive_utc(),
        local_end: draft.end.naive_utc(),
        time_zone_name: None,
        day_shift: 0,
        attendees: draft
            .attendees
            .into_iter()
            .zip(names.into_iter().chain(std::iter::repeat(None)))
            .map(|(address, name)| Attendee {
                name: name.unwrap_or_else(|| address.clone()),
                address,
            })
            .collect(),
        optional_attendees: Vec::new(),
        repeat: Repeat::Never,
        details: draft.description,
        show_as: ShowAs::Busy,
        rooms: Vec::new(),
        location: None,
        options: Default::default(),
    }
}

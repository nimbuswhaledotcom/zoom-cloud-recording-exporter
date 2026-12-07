//! Exporter data model shared by the Zoom API client, enumeration, storage, and
//! the desktop review UI.

use std::fmt;

use chrono::{DateTime, Datelike, Days, Months, NaiveDate, Utc};
use serde::{Deserialize, Serialize};

use crate::error::{ExporterError, Result};

/// An inclusive date range. Zoom's recording-list endpoint accepts calendar
/// dates; windows are always expressed in UTC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DateRange {
    pub start: NaiveDate,
    pub end: NaiveDate,
}

impl DateRange {
    pub fn new(start: NaiveDate, end: NaiveDate) -> Result<Self> {
        if start > end {
            return Err(ExporterError::InvalidDateRange(format!(
                "start date {start} is after end date {end}"
            )));
        }
        Ok(Self { start, end })
    }

    /// Default review window: the last `months` months ending today. This is a
    /// user-facing default, not a claim about Zoom retention.
    pub fn last_months(today: NaiveDate, months: u32) -> Result<Self> {
        let start = today
            .checked_sub_months(Months::new(months))
            .ok_or_else(|| {
                ExporterError::InvalidDateRange(format!(
                    "unable to subtract {months} months from {today}"
                ))
            })?;
        Self::new(start, today)
    }

    /// Splits the range into calendar-month UTC windows. Each window is at most
    /// one month and together they cover the requested range without gaps.
    pub fn month_windows(&self) -> Result<Vec<DateRange>> {
        if self.start > self.end {
            return Err(ExporterError::InvalidDateRange(format!(
                "start date {} is after end date {}",
                self.start, self.end
            )));
        }
        let mut windows = Vec::new();
        let mut cursor = self.start;
        while cursor <= self.end {
            let month_end = last_day_of_month(cursor).ok_or_else(|| {
                ExporterError::InvalidDateRange(format!("unable to find month end for {cursor}"))
            })?;
            let window_end = month_end.min(self.end);
            windows.push(DateRange {
                start: cursor,
                end: window_end,
            });
            cursor = window_end.succ_opt().ok_or_else(|| {
                ExporterError::InvalidDateRange(format!("unable to advance past {window_end}"))
            })?;
        }
        Ok(windows)
    }

    /// Splits a window roughly in half. Returns `None` for a single day, which
    /// cannot be split further when Zoom rejects a range.
    pub fn split(&self) -> Option<(DateRange, DateRange)> {
        let days = (self.end - self.start).num_days();
        if days < 1 {
            return None;
        }
        let midpoint = self.start.checked_add_days(Days::new((days as u64) / 2))?;
        let first = DateRange {
            start: self.start,
            end: midpoint,
        };
        let second_start = midpoint.succ_opt()?;
        if second_start > self.end {
            return None;
        }
        let second = DateRange {
            start: second_start,
            end: self.end,
        };
        Some((first, second))
    }

    pub fn from_query(&self) -> String {
        self.start.format("%Y-%m-%d").to_string()
    }

    pub fn to_query(&self) -> String {
        self.end.format("%Y-%m-%d").to_string()
    }
}

fn last_day_of_month(date: NaiveDate) -> Option<NaiveDate> {
    let year = date.year();
    let month = date.month();
    let first_of_next = if month == 12 {
        NaiveDate::from_ymd_opt(year + 1, 1, 1)?
    } else {
        NaiveDate::from_ymd_opt(year, month + 1, 1)?
    };
    first_of_next.pred_opt()
}

/// Meeting metadata from either the user-recordings list or the per-meeting
/// recording detail endpoint. `meeting_uuid` is the raw Zoom meeting UUID and
/// is the stable meeting identity.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct MeetingSummary {
    pub meeting_uuid: String,
    pub numeric_id: Option<i64>,
    pub topic: Option<String>,
    pub start_time: Option<DateTime<Utc>>,
    pub duration_minutes: Option<i64>,
    pub total_size: Option<i64>,
    pub recording_count: Option<i64>,
}

/// A Zoom recording file. `download_url` is a short-lived signed URL and must
/// never be written to logs.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct RecordingFileInfo {
    pub zoom_file_id: String,
    pub meeting_uuid: String,
    pub file_type: Option<String>,
    pub file_extension: Option<String>,
    pub file_size: Option<i64>,
    pub recording_start: Option<DateTime<Utc>>,
    pub recording_end: Option<DateTime<Utc>>,
    pub recording_type: Option<String>,
    pub status: Option<String>,
    pub download_url: Option<String>,
}

impl fmt::Debug for RecordingFileInfo {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RecordingFileInfo")
            .field("zoom_file_id", &self.zoom_file_id)
            .field("meeting_uuid", &self.meeting_uuid)
            .field("file_type", &self.file_type)
            .field("file_extension", &self.file_extension)
            .field("file_size", &self.file_size)
            .field("recording_start", &self.recording_start)
            .field("recording_end", &self.recording_end)
            .field("recording_type", &self.recording_type)
            .field("status", &self.status)
            .field(
                "download_url",
                &self.download_url.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

/// Exporter-specific availability for a recording file. This is not a core
/// upload status; the core ledger remains authoritative for upload/manifest
/// state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileAvailability {
    Ready,
    Skipped,
    Failed,
}

impl FileAvailability {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Skipped => "skipped",
            Self::Failed => "failed",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "ready" => Some(Self::Ready),
            "skipped" => Some(Self::Skipped),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }
}

/// Exporter-owned download phases. These are deliberately distinct from the
/// core ledger's upload states; the core remains authoritative for upload
/// verification and manifest publication.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadPhase {
    Discovered,
    Queued,
    Downloading,
    Downloaded,
    CoreQueued,
    Manifested,
    Failed,
    Skipped,
    RateLimited,
    ReauthRequired,
    InsufficientDisk,
}

impl DownloadPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Discovered => "discovered",
            Self::Queued => "queued",
            Self::Downloading => "downloading",
            Self::Downloaded => "downloaded",
            Self::CoreQueued => "core_queued",
            Self::Manifested => "manifested",
            Self::Failed => "failed",
            Self::Skipped => "skipped",
            Self::RateLimited => "rate_limited",
            Self::ReauthRequired => "reauth_required",
            Self::InsufficientDisk => "insufficient_disk",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "discovered" => Some(Self::Discovered),
            "queued" => Some(Self::Queued),
            "downloading" => Some(Self::Downloading),
            "downloaded" => Some(Self::Downloaded),
            "core_queued" => Some(Self::CoreQueued),
            "manifested" => Some(Self::Manifested),
            "failed" => Some(Self::Failed),
            "skipped" => Some(Self::Skipped),
            "rate_limited" => Some(Self::RateLimited),
            "reauth_required" => Some(Self::ReauthRequired),
            "insufficient_disk" => Some(Self::InsufficientDisk),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReviewFile {
    pub file: RecordingFileInfo,
    pub availability: FileAvailability,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MeetingReview {
    pub meeting: MeetingSummary,
    pub files: Vec<ReviewFile>,
    pub detail_error: Option<String>,
}

/// A per-item failure that the UI can retry by Zoom recording file ID. A
/// meeting-level failure with no file IDs still identifies the meeting UUID.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ItemFailure {
    pub meeting_uuid: String,
    pub zoom_file_id: Option<String>,
    pub reason: String,
}

/// The review model returned by enumeration. It always exposes the requested
/// and effective windows, and an empty range is an explicit state rather than
/// an error.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EnumerationReview {
    pub requested: DateRange,
    pub effective_windows: Vec<DateRange>,
    pub meetings: Vec<MeetingReview>,
    pub empty: bool,
    pub empty_message: Option<String>,
    pub item_failures: Vec<ItemFailure>,
    /// When Zoom's daily quota is exhausted and the reset is far away, the run
    /// stops cleanly with this time instead of holding a worker for hours.
    pub rate_limited_until: Option<DateTime<Utc>>,
    /// Set when the operator cancelled the run before enumeration finished.
    pub paused: Option<String>,
}

/// One page from `GET /users/me/recordings`. The list endpoint may include
/// recording files; they are retained as a fallback if the per-meeting detail
/// call is denied or the meeting was deleted.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UserRecordingsPage {
    pub meetings: Vec<MeetingListEntry>,
    pub next_page_token: Option<String>,
    pub total_records: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MeetingListEntry {
    pub meeting: MeetingSummary,
    pub files: Vec<RecordingFileInfo>,
}

/// The authoritative per-meeting recording detail response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MeetingRecordings {
    pub meeting: MeetingSummary,
    pub files: Vec<RecordingFileInfo>,
}

/// Classifies a recording file for download. Files that are not completed,
/// lack a download URL, or have no bytes are recorded as skipped with a reason.
pub fn classify_file(file: &RecordingFileInfo) -> (FileAvailability, Option<String>) {
    match file.status.as_deref() {
        Some("completed") => {}
        Some(status) => {
            return (
                FileAvailability::Skipped,
                Some(format!("recording status is {status}")),
            )
        }
        None => {
            return (
                FileAvailability::Skipped,
                Some("recording status is missing".into()),
            )
        }
    }
    if file.download_url.is_none() {
        return (
            FileAvailability::Skipped,
            Some("download URL is missing".into()),
        );
    }
    if file.file_size.unwrap_or(0) <= 0 {
        return (FileAvailability::Skipped, Some("file size is zero".into()));
    }
    (FileAvailability::Ready, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn date(year: i32, month: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(year, month, day).unwrap()
    }

    #[test]
    fn month_windows_split_calendar_months() {
        let range = DateRange::new(date(2024, 1, 15), date(2024, 3, 10)).unwrap();
        let windows = range.month_windows().unwrap();
        assert_eq!(windows.len(), 3);
        assert_eq!(
            windows[0],
            DateRange::new(date(2024, 1, 15), date(2024, 1, 31)).unwrap()
        );
        assert_eq!(
            windows[1],
            DateRange::new(date(2024, 2, 1), date(2024, 2, 29)).unwrap()
        );
        assert_eq!(
            windows[2],
            DateRange::new(date(2024, 3, 1), date(2024, 3, 10)).unwrap()
        );
    }

    #[test]
    fn month_windows_cover_a_single_day() {
        let range = DateRange::new(date(2024, 12, 31), date(2024, 12, 31)).unwrap();
        let windows = range.month_windows().unwrap();
        assert_eq!(windows, vec![range]);
    }

    #[test]
    fn rejects_inverted_range() {
        let error = DateRange::new(date(2024, 2, 1), date(2024, 1, 31)).unwrap_err();
        assert!(matches!(error, ExporterError::InvalidDateRange(_)));
    }

    #[test]
    fn split_produces_two_non_empty_windows() {
        let range = DateRange::new(date(2024, 1, 1), date(2024, 1, 10)).unwrap();
        let (first, second) = range.split().unwrap();
        assert!(first.start <= first.end);
        assert!(second.start <= second.end);
        assert_eq!(first.start, range.start);
        assert_eq!(second.end, range.end);
        assert_eq!(first.end.succ_opt().unwrap(), second.start);
    }

    #[test]
    fn single_day_cannot_split() {
        let range = DateRange::new(date(2024, 1, 1), date(2024, 1, 1)).unwrap();
        assert!(range.split().is_none());
    }

    #[test]
    fn last_months_ends_today() {
        let range = DateRange::last_months(date(2024, 6, 15), 12).unwrap();
        assert_eq!(range.end, date(2024, 6, 15));
        assert_eq!(range.start, date(2023, 6, 15));
    }

    #[test]
    fn classifies_completed_file_as_ready() {
        let file = RecordingFileInfo {
            zoom_file_id: "file-1".into(),
            meeting_uuid: "uuid-1".into(),
            file_type: Some("MP4".into()),
            file_extension: Some("MP4".into()),
            file_size: Some(1024),
            recording_start: None,
            recording_end: None,
            recording_type: Some("shared_screen".into()),
            status: Some("completed".into()),
            download_url: Some("https://zoom.example/file".into()),
        };
        assert_eq!(classify_file(&file), (FileAvailability::Ready, None));
    }

    #[test]
    fn classifies_unavailable_file_as_skipped() {
        let file = RecordingFileInfo {
            zoom_file_id: "file-1".into(),
            meeting_uuid: "uuid-1".into(),
            file_type: None,
            file_extension: None,
            file_size: Some(0),
            recording_start: None,
            recording_end: None,
            recording_type: None,
            status: Some("processing".into()),
            download_url: Some("https://zoom.example/file".into()),
        };
        let (availability, reason) = classify_file(&file);
        assert_eq!(availability, FileAvailability::Skipped);
        assert!(reason.unwrap().contains("processing"));
    }
}

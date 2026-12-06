use crate::agent::{merge_intervals, AgentWorkSlice};
use crate::types::{
    AgentProjectUsage, AgentSession, AgentSummary, AgentUsage, AppSession, AppUsage, DailySummary,
    DayRange, Heartbeat, LiveActivity, ProjectDetail, ProjectUsage, Space, SpaceUsage,
    SpaceWithProjects, TrackerConfig,
};
use chrono::{DateTime, Duration, Utc};
use rusqlite::{functions::FunctionFlags, Connection};
use std::cmp::Reverse;

fn escape_csv(s: &str) -> String {
    if s.contains(',') || s.contains('"') || s.contains('\n') {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

enum ProjectDetails {
    Include,
    Skip,
}

pub struct SessionStore {
    conn: Connection,
    config: TrackerConfig,
    live_activity: Option<LiveActivity>,
}

impl SessionStore {
    pub fn new(conn: Connection, config: TrackerConfig) -> rusqlite::Result<Self> {
        conn.create_scalar_function(
            "clipped_duration",
            4,
            FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
            |context| {
                let timestamp = |index| -> rusqlite::Result<DateTime<Utc>> {
                    let value: String = context.get(index)?;
                    DateTime::parse_from_rfc3339(&value)
                        .map(|value| value.with_timezone(&Utc))
                        .map_err(|error| rusqlite::Error::UserFunctionError(Box::new(error)))
                };
                let start = timestamp(0)?.max(timestamp(2)?);
                let end = timestamp(1)?.min(timestamp(3)?);
                Ok((end - start).num_seconds().max(0))
            },
        )?;
        let store = Self {
            conn,
            config,
            live_activity: None,
        };
        store.init_schema()?;
        Ok(store)
    }

    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    pub fn set_live_activity(&mut self, activity: Option<LiveActivity>) {
        self.live_activity = activity;
    }

    pub fn record_heartbeat(&self, heartbeat: Heartbeat) -> rusqlite::Result<()> {
        let prev_ended_at = self.try_merge(&heartbeat)?;
        if prev_ended_at.is_none() {
            return Ok(());
        }

        let max_interval = self.config.poll_interval_secs as i64;
        let initial_secs = match prev_ended_at.unwrap() {
            Some(prev) => {
                let gap = (heartbeat.timestamp - prev).num_seconds();
                gap.max(1).min(max_interval)
            }
            None => max_interval,
        };

        let started_at = heartbeat.timestamp - Duration::seconds(initial_secs);
        let ended_at = heartbeat.timestamp;

        self.conn.execute(
            "INSERT INTO app_sessions (app_name, bundle_id, window_title, started_at, ended_at, duration_secs, is_idle, metadata, project, detail)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, '{}', ?8, ?9)",
            rusqlite::params![
                heartbeat.app_name,
                heartbeat.bundle_id,
                heartbeat.window_title,
                started_at.to_rfc3339(),
                ended_at.to_rfc3339(),
                initial_secs,
                heartbeat.is_idle,
                heartbeat.project,
                heartbeat.detail,
            ],
        )?;
        Ok(())
    }

    fn try_merge(&self, heartbeat: &Heartbeat) -> rusqlite::Result<Option<Option<DateTime<Utc>>>> {
        let result: rusqlite::Result<(i64, String, String, String, bool, Option<String>)> = self.conn.query_row(
            "SELECT id, bundle_id, started_at, ended_at, is_idle, project FROM app_sessions ORDER BY id DESC LIMIT 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?)),
        );

        let (id, bundle_id, started_at_str, ended_at_str, is_idle, project) = match result {
            Ok(row) => row,
            Err(rusqlite::Error::QueryReturnedNoRows) => return Ok(Some(None)),
            Err(e) => return Err(e),
        };

        let ended_at = DateTime::parse_from_rfc3339(&ended_at_str)
            .unwrap()
            .with_timezone(&Utc);

        if bundle_id != heartbeat.bundle_id
            || is_idle != heartbeat.is_idle
            || project != heartbeat.project
        {
            return Ok(Some(Some(ended_at)));
        }

        let clock_moved_back = heartbeat.timestamp < ended_at;
        let gap = (heartbeat.timestamp - ended_at).num_seconds();

        if clock_moved_back || gap > self.config.merge_gap_secs {
            return Ok(Some(Some(ended_at)));
        }

        let started_at = DateTime::parse_from_rfc3339(&started_at_str)
            .unwrap()
            .with_timezone(&Utc);
        let new_duration = (heartbeat.timestamp - started_at).num_seconds();

        self.conn.execute(
            "UPDATE app_sessions SET ended_at = ?1, duration_secs = ?2 WHERE id = ?3",
            rusqlite::params![heartbeat.timestamp.to_rfc3339(), new_duration, id],
        )?;

        Ok(None)
    }

    pub fn get_sessions(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> rusqlite::Result<Vec<AppSession>> {
        if start >= end {
            return Ok(Vec::new());
        }
        let mut stmt = self.conn.prepare(
            "SELECT id, app_name, bundle_id, window_title, started_at, ended_at, duration_secs, is_idle, metadata, project, detail
             FROM app_sessions
             WHERE started_at < ?2 AND ended_at > ?1
             ORDER BY started_at ASC",
        )?;
        let rows = stmt.query_map(
            rusqlite::params![start.to_rfc3339(), end.to_rfc3339()],
            |row| Self::row_to_session(row).map(|session| Self::clamp_session(session, start, end)),
        )?;
        rows.collect()
    }

    pub fn get_daily_summary(&self, day: &DayRange) -> rusqlite::Result<DailySummary> {
        let start = day.start.to_rfc3339();
        let end = day.end.to_rfc3339();

        let now = Utc::now().to_rfc3339();
        self.conn.execute(
            "DELETE FROM app_exclusions WHERE expires_at IS NOT NULL AND expires_at < ?1",
            rusqlite::params![now],
        )?;

        let mut stmt = self.conn.prepare(
            "SELECT s.app_name, s.bundle_id,
                SUM(CASE WHEN s.started_at >= ?1 AND s.ended_at <= ?2 THEN s.duration_secs
                         ELSE clipped_duration(s.started_at, s.ended_at, ?1, ?2) END) AS total_secs,
                COUNT(*), s.is_idle
             FROM app_sessions s
             LEFT JOIN app_exclusions e ON s.bundle_id = e.bundle_id
             WHERE s.started_at < ?2 AND s.ended_at > ?1 AND s.is_idle IN (0, 1)
             AND e.bundle_id IS NULL
             GROUP BY s.bundle_id, s.is_idle
             ORDER BY total_secs DESC",
        )?;

        let rows = stmt.query_map(rusqlite::params![start, end], |row| {
            Ok((
                AppUsage {
                    app_name: row.get(0)?,
                    bundle_id: row.get(1)?,
                    total_secs: row.get(2)?,
                    session_count: row.get(3)?,
                },
                row.get::<_, bool>(4)?,
            ))
        })?;
        let mut total_active = 0;
        let mut total_idle = 0;
        let mut apps = Vec::new();
        for row in rows {
            let (app, is_idle) = row?;
            if is_idle {
                total_idle += app.total_secs;
            } else {
                total_active += app.total_secs;
                apps.push(app);
            }
        }

        let now = Utc::now();
        let live_activity = self.live_activity.as_ref().filter(|activity| {
            day.start <= now
                && now < day.end
                && activity.expires_at > now
                && apps.iter().any(|app| app.bundle_id == activity.bundle_id)
        });

        Ok(DailySummary {
            date: day.date.clone(),
            total_active_secs: total_active,
            total_idle_secs: total_idle,
            apps,
            live_activity: live_activity.cloned(),
        })
    }

    pub fn get_app_averages(
        &self,
        bundle_id: &str,
        week_start: DateTime<Utc>,
        month_start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> rusqlite::Result<(f64, f64)> {
        let week_start = week_start.to_rfc3339();
        let month_start = month_start.to_rfc3339();
        let end = end.to_rfc3339();

        let week_avg: f64 = self.conn.query_row(
            "SELECT COALESCE(CAST(SUM(
                CASE WHEN started_at >= ?2 AND ended_at <= ?3 THEN duration_secs
                     ELSE clipped_duration(started_at, ended_at, ?2, ?3) END
             ) AS REAL) / 7.0, 0.0)
             FROM app_sessions
             WHERE bundle_id = ?1 AND is_idle = 0
             AND started_at < ?3 AND ended_at > ?2",
            rusqlite::params![bundle_id, week_start, end],
            |row| row.get(0),
        )?;

        let month_avg: f64 = self.conn.query_row(
            "SELECT COALESCE(CAST(SUM(
                CASE WHEN started_at >= ?2 AND ended_at <= ?3 THEN duration_secs
                     ELSE clipped_duration(started_at, ended_at, ?2, ?3) END
             ) AS REAL) / 30.0, 0.0)
             FROM app_sessions
             WHERE bundle_id = ?1 AND is_idle = 0
             AND started_at < ?3 AND ended_at > ?2",
            rusqlite::params![bundle_id, month_start, end],
            |row| row.get(0),
        )?;

        Ok((week_avg, month_avg))
    }

    pub fn get_app_sessions(
        &self,
        day: &DayRange,
        bundle_id: &str,
    ) -> rusqlite::Result<Vec<AppSession>> {
        let start = day.start.to_rfc3339();
        let end = day.end.to_rfc3339();

        let mut stmt = self.conn.prepare(
            "SELECT id, app_name, bundle_id, window_title, started_at, ended_at, duration_secs, is_idle, metadata, project, detail
             FROM app_sessions
             WHERE started_at < ?2 AND ended_at > ?1 AND bundle_id = ?3 AND is_idle = 0
             ORDER BY started_at DESC",
        )?;
        let rows = stmt.query_map(rusqlite::params![start, end, bundle_id], |row| {
            Self::row_to_session(row)
                .map(|session| Self::clamp_session(session, day.start, day.end))
        })?;
        rows.collect()
    }

    pub fn add_exclusion(
        &self,
        bundle_id: &str,
        app_name: &str,
        expires_at: Option<&str>,
    ) -> rusqlite::Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO app_exclusions (bundle_id, app_name, expires_at) VALUES (?1, ?2, ?3)",
            rusqlite::params![bundle_id, app_name, expires_at],
        )?;
        Ok(())
    }

    pub fn remove_exclusion(&self, bundle_id: &str) -> rusqlite::Result<()> {
        self.conn.execute(
            "DELETE FROM app_exclusions WHERE bundle_id = ?1",
            rusqlite::params![bundle_id],
        )?;
        Ok(())
    }

    pub fn get_exclusions(&self) -> rusqlite::Result<Vec<(String, String, Option<String>)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT bundle_id, app_name, expires_at FROM app_exclusions")?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
        rows.collect()
    }

    pub fn get_app_projects(
        &self,
        day: &DayRange,
        bundle_id: &str,
    ) -> rusqlite::Result<Vec<ProjectUsage>> {
        let start = day.start.to_rfc3339();
        let end = day.end.to_rfc3339();
        self.clean_expired_project_exclusions()?;

        let mut stmt = self.conn.prepare(
            "SELECT s.project,
                SUM(CASE WHEN s.started_at >= ?1 AND s.ended_at <= ?2 THEN s.duration_secs
                         ELSE clipped_duration(s.started_at, s.ended_at, ?1, ?2) END) AS total_secs,
                COUNT(*)
             FROM app_sessions s
             LEFT JOIN project_exclusions pe ON s.project = pe.project
             WHERE s.started_at < ?2 AND s.ended_at > ?1 AND s.bundle_id = ?3
             AND s.is_idle = 0 AND s.project IS NOT NULL
             AND pe.project IS NULL
             GROUP BY s.project
             HAVING total_secs >= 60
             ORDER BY total_secs DESC",
        )?;

        let projects: Vec<(String, i64, i64)> = stmt
            .query_map(rusqlite::params![start, end, bundle_id], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        let mut result = Vec::with_capacity(projects.len());
        for (project, total_secs, session_count) in projects {
            let mut detail_stmt = self.conn.prepare(
                "SELECT detail,
                    SUM(CASE WHEN started_at >= ?1 AND ended_at <= ?2 THEN duration_secs
                             ELSE clipped_duration(started_at, ended_at, ?1, ?2) END) AS total_secs
                 FROM app_sessions
                 WHERE started_at < ?2 AND ended_at > ?1 AND bundle_id = ?3
                 AND is_idle = 0 AND project = ?4 AND detail IS NOT NULL
                 GROUP BY detail
                 HAVING total_secs >= 60
                 ORDER BY total_secs DESC",
            )?;

            let details: Vec<ProjectDetail> = detail_stmt
                .query_map(rusqlite::params![start, end, bundle_id, project], |row| {
                    Ok(ProjectDetail {
                        label: row.get(0)?,
                        total_secs: row.get(1)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;

            result.push(ProjectUsage {
                project,
                total_secs,
                active_secs: total_secs,
                agent_secs: 0,
                session_count,
                details,
            });
        }

        Ok(result)
    }

    pub fn get_daily_projects(&self, day: &DayRange) -> rusqlite::Result<Vec<ProjectUsage>> {
        self.read_daily_projects(day, ProjectDetails::Include)
    }

    fn read_daily_projects(
        &self,
        day: &DayRange,
        detail_level: ProjectDetails,
    ) -> rusqlite::Result<Vec<ProjectUsage>> {
        let start = day.start.to_rfc3339();
        let end = day.end.to_rfc3339();
        self.clean_expired_project_exclusions()?;

        let day_start = day.start;
        let day_end = day.end;

        let mut active_stmt = self.conn.prepare(
            "SELECT s.project, s.started_at, s.ended_at, s.duration_secs
             FROM app_sessions s
             LEFT JOIN project_exclusions pe ON s.project = pe.project
             WHERE s.started_at < ?2 AND s.ended_at > ?1
             AND s.is_idle = 0 AND s.project IS NOT NULL
             AND pe.project IS NULL",
        )?;

        struct ActiveRow {
            project: String,
            start: DateTime<Utc>,
            end: DateTime<Utc>,
        }

        let active_rows: Vec<ActiveRow> = active_stmt
            .query_map(rusqlite::params![start, end], |row| {
                let started_str: String = row.get(1)?;
                let ended_str: String = row.get(2)?;
                let started_at = DateTime::parse_from_rfc3339(&started_str)
                    .unwrap()
                    .with_timezone(&Utc);
                let ended_at = DateTime::parse_from_rfc3339(&ended_str)
                    .unwrap()
                    .with_timezone(&Utc);
                Ok(ActiveRow {
                    project: row.get(0)?,
                    start: started_at.max(day_start),
                    end: ended_at.min(day_end),
                })
            })?
            .filter_map(|r| r.ok())
            .filter(|r| r.end > r.start)
            .collect();

        let mut agent_stmt = self.conn.prepare(
            "SELECT s.project, s.started_at, s.ended_at
             FROM agent_sessions s
             LEFT JOIN project_exclusions pe ON s.project = pe.project
             WHERE s.started_at < ?2 AND s.ended_at > ?1
             AND pe.project IS NULL",
        )?;

        struct AgentRow {
            project: String,
            start: DateTime<Utc>,
            end: DateTime<Utc>,
        }

        let agent_rows: Vec<AgentRow> = agent_stmt
            .query_map(rusqlite::params![start, end], |row| {
                let started_str: String = row.get(1)?;
                let ended_str: String = row.get(2)?;
                let start = DateTime::parse_from_rfc3339(&started_str)
                    .unwrap()
                    .with_timezone(&Utc)
                    .max(day_start);
                let end = DateTime::parse_from_rfc3339(&ended_str)
                    .unwrap()
                    .with_timezone(&Utc)
                    .min(day_end);
                Ok(AgentRow {
                    project: row.get(0)?,
                    start,
                    end,
                })
            })?
            .filter_map(|r| r.ok())
            .filter(|r| r.end > r.start)
            .collect();

        let mut active_map: std::collections::HashMap<String, Vec<_>> =
            std::collections::HashMap::new();
        let mut session_counts: std::collections::HashMap<String, i64> =
            std::collections::HashMap::new();
        for row in &active_rows {
            active_map
                .entry(row.project.clone())
                .or_default()
                .push((row.start, row.end));
            *session_counts.entry(row.project.clone()).or_insert(0) += 1;
        }

        let mut agent_map: std::collections::HashMap<String, Vec<_>> =
            std::collections::HashMap::new();
        for row in &agent_rows {
            agent_map
                .entry(row.project.clone())
                .or_default()
                .push((row.start, row.end));
        }

        let all_projects: std::collections::HashSet<String> =
            active_map.keys().chain(agent_map.keys()).cloned().collect();

        let mut result: Vec<ProjectUsage> = Vec::new();

        for project in &all_projects {
            let active_intervals = active_map.remove(project).unwrap_or_default();
            let agent_intervals = agent_map.remove(project).unwrap_or_default();

            let merged_active = merge_intervals(active_intervals.clone());
            let active_secs = merged_active
                .iter()
                .map(|(start, end)| *end - *start)
                .sum::<Duration>()
                .num_seconds();

            let mut all_intervals = active_intervals.clone();
            all_intervals.extend(agent_intervals);
            let merged_all = merge_intervals(all_intervals);
            let total_secs = merged_all
                .iter()
                .map(|(start, end)| *end - *start)
                .sum::<Duration>()
                .num_seconds();

            let agent_secs = total_secs - active_secs;

            if total_secs < 60 {
                continue;
            }

            let session_count = session_counts.get(project).copied().unwrap_or(0);

            let details = if matches!(detail_level, ProjectDetails::Include) {
                let mut detail_stmt = self.conn.prepare(
                    "SELECT detail,
                        SUM(CASE WHEN started_at >= ?1 AND ended_at <= ?2 THEN duration_secs
                                 ELSE clipped_duration(started_at, ended_at, ?1, ?2) END) AS total_secs
                     FROM app_sessions
                     WHERE started_at < ?2 AND ended_at > ?1
                     AND is_idle = 0 AND project = ?3 AND detail IS NOT NULL
                     GROUP BY detail
                     HAVING total_secs >= 30
                     ORDER BY total_secs DESC
                     LIMIT 10",
                )?;

                let details = detail_stmt
                    .query_map(rusqlite::params![start, end, project], |row| {
                        Ok(ProjectDetail {
                            label: row.get(0)?,
                            total_secs: row.get(1)?,
                        })
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                details
            } else {
                Vec::new()
            };

            result.push(ProjectUsage {
                project: project.clone(),
                total_secs,
                active_secs,
                agent_secs,
                session_count,
                details,
            });
        }

        result.sort_by_key(|item| Reverse(item.total_secs));

        Ok(result)
    }

    fn row_to_session(row: &rusqlite::Row) -> rusqlite::Result<AppSession> {
        let started_str: String = row.get(4)?;
        let ended_str: String = row.get(5)?;
        Ok(AppSession {
            id: row.get(0)?,
            app_name: row.get(1)?,
            bundle_id: row.get(2)?,
            window_title: row.get(3)?,
            started_at: DateTime::parse_from_rfc3339(&started_str)
                .unwrap()
                .with_timezone(&Utc),
            ended_at: DateTime::parse_from_rfc3339(&ended_str)
                .unwrap()
                .with_timezone(&Utc),
            duration_secs: row.get(6)?,
            is_idle: row.get(7)?,
            metadata: row.get(8)?,
            project: row.get(9)?,
            detail: row.get(10)?,
        })
    }

    fn clamp_session(
        mut session: AppSession,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> AppSession {
        if session.started_at < start || session.ended_at > end {
            session.started_at = session.started_at.max(start);
            session.ended_at = session.ended_at.min(end);
            session.duration_secs = (session.ended_at - session.started_at).num_seconds().max(0);
        }
        session
    }

    pub fn create_space(
        &self,
        name: &str,
        color: &str,
        initials: &str,
        emoji: Option<&str>,
    ) -> rusqlite::Result<Space> {
        self.conn.execute(
            "INSERT INTO spaces (name, color, initials, emoji) VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![name, color, initials, emoji],
        )?;
        let id = self.conn.last_insert_rowid();
        Ok(Space {
            id,
            name: name.to_string(),
            color: color.to_string(),
            initials: initials.to_string(),
            emoji: emoji.map(String::from),
        })
    }

    pub fn update_space(
        &self,
        id: i64,
        name: &str,
        color: &str,
        initials: &str,
        emoji: Option<&str>,
    ) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE spaces SET name = ?1, color = ?2, initials = ?3, emoji = ?4 WHERE id = ?5",
            rusqlite::params![name, color, initials, emoji, id],
        )?;
        Ok(())
    }

    pub fn delete_space(&self, id: i64) -> rusqlite::Result<()> {
        self.conn.execute(
            "DELETE FROM space_projects WHERE space_id = ?1",
            rusqlite::params![id],
        )?;
        self.conn
            .execute("DELETE FROM spaces WHERE id = ?1", rusqlite::params![id])?;
        Ok(())
    }

    pub fn get_spaces(&self) -> rusqlite::Result<Vec<SpaceWithProjects>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, name, color, initials, emoji FROM spaces ORDER BY name")?;
        let spaces: Vec<Space> = stmt
            .query_map([], |row| {
                Ok(Space {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    color: row.get(2)?,
                    initials: row.get(3)?,
                    emoji: row.get(4)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        let mut result = Vec::with_capacity(spaces.len());
        let mut proj_stmt = self
            .conn
            .prepare("SELECT project FROM space_projects WHERE space_id = ?1 ORDER BY project")?;
        for space in spaces {
            let projects: Vec<String> = proj_stmt
                .query_map(rusqlite::params![space.id], |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            result.push(SpaceWithProjects { space, projects });
        }
        Ok(result)
    }

    pub fn add_project_to_space(&self, space_id: i64, project: &str) -> rusqlite::Result<()> {
        self.conn.execute(
            "DELETE FROM space_projects WHERE project = ?1",
            rusqlite::params![project],
        )?;
        self.conn.execute(
            "INSERT INTO space_projects (space_id, project) VALUES (?1, ?2)",
            rusqlite::params![space_id, project],
        )?;
        Ok(())
    }

    pub fn remove_project_from_space(&self, space_id: i64, project: &str) -> rusqlite::Result<()> {
        self.conn.execute(
            "DELETE FROM space_projects WHERE space_id = ?1 AND project = ?2",
            rusqlite::params![space_id, project],
        )?;
        Ok(())
    }

    pub fn get_daily_spaces(&self, day: &DayRange) -> rusqlite::Result<Vec<SpaceUsage>> {
        let projects = self.get_daily_projects(day)?;

        let mut space_map: std::collections::HashMap<Option<i64>, Vec<ProjectUsage>> =
            std::collections::HashMap::new();
        let mut space_lookup: std::collections::HashMap<i64, Space> =
            std::collections::HashMap::new();

        let mut stmt = self.conn.prepare(
            "SELECT sp.space_id, s.id, s.name, s.color, s.initials, s.emoji
             FROM space_projects sp
             JOIN spaces s ON sp.space_id = s.id
             WHERE sp.project = ?1",
        )?;

        for project in projects {
            let space: Option<Space> = stmt
                .query_row(rusqlite::params![project.project], |row| {
                    Ok(Space {
                        id: row.get(1)?,
                        name: row.get(2)?,
                        color: row.get(3)?,
                        initials: row.get(4)?,
                        emoji: row.get(5)?,
                    })
                })
                .ok();

            let key = space.as_ref().map(|s| s.id);
            if let Some(s) = space {
                space_lookup.entry(s.id).or_insert(s);
            }
            space_map.entry(key).or_default().push(project);
        }

        let mut result: Vec<SpaceUsage> = Vec::new();

        let mut grouped: Vec<(Option<i64>, Vec<ProjectUsage>)> = space_map.into_iter().collect();
        grouped.sort_by(|a, b| {
            let a_secs: i64 = a.1.iter().map(|p| p.total_secs).sum();
            let b_secs: i64 = b.1.iter().map(|p| p.total_secs).sum();
            b_secs.cmp(&a_secs)
        });

        for (space_id, projects) in grouped {
            let total_secs = projects.iter().map(|p| p.total_secs).sum();
            let session_count = projects.iter().map(|p| p.session_count).sum();
            let space = space_id.and_then(|id| space_lookup.remove(&id));

            result.push(SpaceUsage {
                space,
                projects,
                total_secs,
                session_count,
            });
        }

        Ok(result)
    }

    pub fn export_space_csv(&self, space_id: i64, days: &[DayRange]) -> rusqlite::Result<String> {
        let mut stmt = self
            .conn
            .prepare("SELECT project FROM space_projects WHERE space_id = ?1")?;
        let space_projects: Vec<String> = stmt
            .query_map(rusqlite::params![space_id], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?;

        let mut csv =
            String::from("date,project,active_secs,agent_secs,total_secs,session_count\n");

        for day in days {
            let projects = self.read_daily_projects(day, ProjectDetails::Skip)?;

            let project_map: std::collections::HashMap<&str, &ProjectUsage> =
                projects.iter().map(|p| (p.project.as_str(), p)).collect();

            for sp in &space_projects {
                match project_map.get(sp.as_str()) {
                    Some(p) => {
                        csv.push_str(&format!(
                            "{},{},{},{},{},{}\n",
                            day.date,
                            escape_csv(sp),
                            p.active_secs,
                            p.agent_secs,
                            p.total_secs,
                            p.session_count,
                        ));
                    }
                    None => {
                        csv.push_str(&format!("{},{},0,0,0,0\n", day.date, escape_csv(sp)));
                    }
                }
            }
        }

        Ok(csv)
    }

    pub fn get_all_projects(&self) -> rusqlite::Result<Vec<(String, i64)>> {
        self.clean_expired_project_exclusions()?;
        let mut stmt = self.conn.prepare(
            "SELECT s.project, s.started_at, s.ended_at
             FROM (
                 SELECT project, started_at, ended_at FROM app_sessions
                 WHERE project IS NOT NULL AND is_idle = 0
                 UNION ALL
                 SELECT project, started_at, ended_at FROM agent_sessions
             ) s
             LEFT JOIN project_exclusions pe ON s.project = pe.project
             WHERE pe.project IS NULL",
        )?;
        let rows = stmt.query_map([], |row| {
            let started_at: String = row.get(1)?;
            let ended_at: String = row.get(2)?;
            Ok((
                row.get::<_, String>(0)?,
                DateTime::parse_from_rfc3339(&started_at)
                    .unwrap()
                    .with_timezone(&Utc),
                DateTime::parse_from_rfc3339(&ended_at)
                    .unwrap()
                    .with_timezone(&Utc),
            ))
        })?;
        let mut intervals: std::collections::HashMap<String, Vec<_>> =
            std::collections::HashMap::new();
        for row in rows {
            let (project, start, end) = row?;
            if end > start {
                intervals.entry(project).or_default().push((start, end));
            }
        }

        let mut projects = Vec::new();
        for (project, ranges) in intervals {
            let total_secs = merge_intervals(ranges)
                .iter()
                .map(|(start, end)| *end - *start)
                .sum::<Duration>()
                .num_seconds();
            if total_secs >= 60 {
                projects.push((project, total_secs));
            }
        }
        projects.sort_by(|(left_name, left_secs), (right_name, right_secs)| {
            right_secs
                .cmp(left_secs)
                .then_with(|| left_name.cmp(right_name))
        });
        Ok(projects)
    }

    pub fn add_project_exclusion(
        &self,
        project: &str,
        expires_at: Option<&str>,
    ) -> rusqlite::Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO project_exclusions (project, expires_at) VALUES (?1, ?2)",
            rusqlite::params![project, expires_at],
        )?;
        Ok(())
    }

    pub fn remove_project_exclusion(&self, project: &str) -> rusqlite::Result<()> {
        self.conn.execute(
            "DELETE FROM project_exclusions WHERE project = ?1",
            rusqlite::params![project],
        )?;
        Ok(())
    }

    pub fn get_project_exclusions(&self) -> rusqlite::Result<Vec<(String, Option<String>)>> {
        self.clean_expired_project_exclusions()?;
        let mut stmt = self
            .conn
            .prepare("SELECT project, expires_at FROM project_exclusions")?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect()
    }

    fn clean_expired_project_exclusions(&self) -> rusqlite::Result<()> {
        let now = Utc::now().to_rfc3339();
        self.conn.execute(
            "DELETE FROM project_exclusions WHERE expires_at IS NOT NULL AND expires_at < ?1",
            rusqlite::params![now],
        )?;
        Ok(())
    }

    pub fn is_excluded(&self, bundle_id: &str) -> rusqlite::Result<bool> {
        let now = Utc::now().to_rfc3339();
        self.conn.execute(
            "DELETE FROM app_exclusions WHERE expires_at IS NOT NULL AND expires_at < ?1",
            rusqlite::params![now],
        )?;

        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM app_exclusions WHERE bundle_id = ?1",
            rusqlite::params![bundle_id],
            |row| row.get(0),
        )?;
        Ok(count > 0)
    }

    pub fn get_agent_scan_cursor(&self) -> rusqlite::Result<i64> {
        let result: rusqlite::Result<i64> = self.conn.query_row(
            "SELECT last_scanned_ms FROM agent_scan_cursor WHERE id = 1",
            [],
            |row| row.get(0),
        );
        match result {
            Ok(ms) => Ok(ms),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(0),
            Err(e) => Err(e),
        }
    }

    pub fn set_agent_scan_cursor(&self, ms: i64) -> rusqlite::Result<()> {
        self.conn.execute(
            "INSERT INTO agent_scan_cursor (id, last_scanned_ms) VALUES (1, ?1)
             ON CONFLICT(id) DO UPDATE SET last_scanned_ms = ?1",
            rusqlite::params![ms],
        )?;
        Ok(())
    }

    pub fn upsert_agent_sessions(&self, slices: &[AgentWorkSlice]) -> rusqlite::Result<()> {
        let transaction = self.conn.unchecked_transaction()?;
        let mut seen_refs: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for slice in slices {
            if seen_refs.insert(&slice.session_ref) {
                transaction.execute(
                    "DELETE FROM agent_sessions WHERE session_ref = ?1",
                    rusqlite::params![slice.session_ref],
                )?;
            }
        }

        let mut stmt = transaction.prepare(
            "INSERT INTO agent_sessions (agent, project, session_ref, started_at, ended_at, duration_secs)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )?;

        for slice in slices {
            stmt.execute(rusqlite::params![
                slice.agent,
                slice.project,
                slice.session_ref,
                slice.started_at.to_rfc3339(),
                slice.ended_at.to_rfc3339(),
                slice.duration_secs,
            ])?;
        }
        drop(stmt);
        transaction.commit()
    }

    pub fn get_daily_agent_summary(&self, day: &DayRange) -> rusqlite::Result<AgentSummary> {
        let start = day.start.to_rfc3339();
        let end = day.end.to_rfc3339();
        self.clean_expired_project_exclusions()?;

        let mut stmt = self.conn.prepare(
            "SELECT s.id, s.agent, s.project, s.session_ref, s.started_at, s.ended_at, s.duration_secs
             FROM agent_sessions s
             LEFT JOIN project_exclusions pe ON s.project = pe.project
             WHERE s.started_at < ?2 AND s.ended_at > ?1
             AND pe.project IS NULL
             ORDER BY s.project, s.agent, s.started_at",
        )?;

        let sessions: Vec<AgentSession> = stmt
            .query_map(rusqlite::params![start, end], |row| {
                let started_str: String = row.get(4)?;
                let ended_str: String = row.get(5)?;
                Ok(AgentSession {
                    id: row.get(0)?,
                    agent: row.get(1)?,
                    project: row.get(2)?,
                    session_ref: row.get(3)?,
                    started_at: DateTime::parse_from_rfc3339(&started_str)
                        .unwrap()
                        .with_timezone(&Utc),
                    ended_at: DateTime::parse_from_rfc3339(&ended_str)
                        .unwrap()
                        .with_timezone(&Utc),
                    duration_secs: row.get(6)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        let day_start = day.start;
        let day_end = day.end;

        let mut project_map: std::collections::HashMap<String, Vec<&AgentSession>> =
            std::collections::HashMap::new();
        for session in &sessions {
            project_map
                .entry(session.project.clone())
                .or_default()
                .push(session);
        }

        let mut projects: Vec<AgentProjectUsage> = Vec::new();
        let mut total_agent_secs: i64 = 0;

        for (project, proj_sessions) in &project_map {
            let all_intervals: Vec<(DateTime<Utc>, DateTime<Utc>)> = proj_sessions
                .iter()
                .map(|s| {
                    let clamped_start = s.started_at.max(day_start);
                    let clamped_end = s.ended_at.min(day_end);
                    (clamped_start, clamped_end)
                })
                .filter(|(s, e)| e > s)
                .collect();

            let merged = merge_intervals(all_intervals);
            let deduped_secs = merged
                .iter()
                .map(|(start, end)| *end - *start)
                .sum::<Duration>()
                .num_seconds();

            let mut agent_map: std::collections::HashMap<&str, (Duration, i64)> =
                std::collections::HashMap::new();
            for session in proj_sessions {
                let clamped_start = session.started_at.max(day_start);
                let clamped_end = session.ended_at.min(day_end);
                let duration = (clamped_end - clamped_start).max(Duration::zero());
                let entry = agent_map
                    .entry(&session.agent)
                    .or_insert((Duration::zero(), 0));
                entry.0 += duration;
                entry.1 += 1;
            }

            let agents: Vec<AgentUsage> = agent_map
                .into_iter()
                .map(|(agent, (duration, count))| AgentUsage {
                    agent: agent.to_string(),
                    total_secs: duration.num_seconds(),
                    session_count: count,
                })
                .collect();

            total_agent_secs += deduped_secs;
            projects.push(AgentProjectUsage {
                project: project.clone(),
                total_secs: deduped_secs,
                session_count: proj_sessions.len() as i64,
                agents,
            });
        }

        projects.sort_by_key(|project| Reverse(project.total_secs));

        Ok(AgentSummary {
            date: day.date.clone(),
            total_agent_secs,
            projects,
        })
    }

    fn init_schema(&self) -> rusqlite::Result<()> {
        self.conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS app_sessions (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                app_name TEXT NOT NULL,
                bundle_id TEXT NOT NULL,
                window_title TEXT DEFAULT '',
                started_at TEXT NOT NULL,
                ended_at TEXT NOT NULL,
                duration_secs INTEGER NOT NULL,
                is_idle BOOLEAN DEFAULT 0,
                metadata TEXT DEFAULT '{}',
                project TEXT,
                detail TEXT
            );
            CREATE INDEX IF NOT EXISTS idx_sessions_started ON app_sessions(started_at);
            CREATE INDEX IF NOT EXISTS idx_sessions_bundle ON app_sessions(bundle_id);
            CREATE INDEX IF NOT EXISTS idx_sessions_idle ON app_sessions(is_idle);
            CREATE INDEX IF NOT EXISTS idx_sessions_idle_ended ON app_sessions(is_idle, ended_at);

            CREATE TABLE IF NOT EXISTS app_exclusions (
                bundle_id TEXT PRIMARY KEY,
                app_name TEXT NOT NULL,
                expires_at TEXT
            );

            CREATE TABLE IF NOT EXISTS project_exclusions (
                project TEXT PRIMARY KEY,
                expires_at TEXT
            );

            CREATE TABLE IF NOT EXISTS spaces (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                name TEXT NOT NULL UNIQUE,
                color TEXT NOT NULL,
                initials TEXT NOT NULL,
                emoji TEXT
            );

            CREATE TABLE IF NOT EXISTS space_projects (
                space_id INTEGER NOT NULL REFERENCES spaces(id) ON DELETE CASCADE,
                project TEXT NOT NULL,
                PRIMARY KEY (space_id, project)
            );
            CREATE INDEX IF NOT EXISTS idx_space_projects_project ON space_projects(project);

            CREATE TABLE IF NOT EXISTS agent_sessions (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                agent TEXT NOT NULL,
                project TEXT NOT NULL,
                session_ref TEXT NOT NULL,
                started_at TEXT NOT NULL,
                ended_at TEXT NOT NULL,
                duration_secs INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_agent_sessions_started ON agent_sessions(started_at);
            CREATE INDEX IF NOT EXISTS idx_agent_sessions_project ON agent_sessions(project);
            CREATE INDEX IF NOT EXISTS idx_agent_sessions_ref ON agent_sessions(session_ref);
            CREATE INDEX IF NOT EXISTS idx_agent_sessions_ended ON agent_sessions(ended_at);

            CREATE TABLE IF NOT EXISTS agent_scan_cursor (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                last_scanned_ms INTEGER NOT NULL
            );

            PRAGMA journal_mode=WAL;",
        )?;

        self.migrate_add_project_columns()?;

        self.conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_sessions_project ON app_sessions(project);
             CREATE INDEX IF NOT EXISTS idx_sessions_project_idle_ended ON app_sessions(project, is_idle, ended_at);",
        )?;

        Ok(())
    }

    fn migrate_add_project_columns(&self) -> rusqlite::Result<()> {
        let has_project: bool = self
            .conn
            .prepare("SELECT sql FROM sqlite_master WHERE type='table' AND name='app_sessions'")?
            .query_row([], |row| {
                let sql: String = row.get(0)?;
                Ok(sql.contains("project"))
            })
            .unwrap_or(false);

        if !has_project {
            self.conn
                .execute_batch("ALTER TABLE app_sessions ADD COLUMN project TEXT;")?;
            self.conn
                .execute_batch("ALTER TABLE app_sessions ADD COLUMN detail TEXT;")?;
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::TrackerConfig;
    use chrono::Utc;
    use rusqlite::Connection;

    fn test_store() -> SessionStore {
        let conn = Connection::open_in_memory().unwrap();
        SessionStore::new(conn, TrackerConfig::default()).unwrap()
    }

    fn utc_day(date: &str) -> DayRange {
        let start = DateTime::parse_from_rfc3339(&format!("{date}T00:00:00Z"))
            .unwrap()
            .with_timezone(&Utc);
        DayRange {
            date: date.to_string(),
            start,
            end: start + Duration::days(1),
        }
    }

    fn heartbeat(app: &str, bundle: &str) -> Heartbeat {
        Heartbeat {
            app_name: app.to_string(),
            bundle_id: bundle.to_string(),
            window_title: String::new(),
            is_idle: false,
            timestamp: Utc::now(),
            project: None,
            detail: None,
        }
    }

    #[test]
    fn consecutive_heartbeats_same_app_merge_into_one_session() {
        let store = test_store();
        let t1 = Utc::now();
        let t2 = t1 + chrono::Duration::seconds(5);

        let hb1 = Heartbeat {
            app_name: "Safari".to_string(),
            bundle_id: "com.apple.Safari".to_string(),
            window_title: String::new(),
            is_idle: false,
            timestamp: t1,
            project: None,
            detail: None,
        };
        let hb2 = Heartbeat {
            app_name: "Safari".to_string(),
            bundle_id: "com.apple.Safari".to_string(),
            window_title: String::new(),
            is_idle: false,
            timestamp: t2,
            project: None,
            detail: None,
        };

        store.record_heartbeat(hb1).unwrap();
        store.record_heartbeat(hb2).unwrap();

        let sessions = store
            .get_sessions(
                t1 - chrono::Duration::hours(1),
                t2 + chrono::Duration::hours(1),
            )
            .unwrap();

        assert_eq!(sessions.len(), 1, "should merge into one session");
        assert_eq!(sessions[0].duration_secs, 10);
        assert_eq!(sessions[0].started_at, t1 - chrono::Duration::seconds(5));
        assert_eq!(sessions[0].ended_at, t2);
    }

    #[test]
    fn different_apps_create_separate_sessions() {
        let store = test_store();
        let t1 = Utc::now();
        let t2 = t1 + chrono::Duration::seconds(5);

        let hb1 = Heartbeat {
            app_name: "Safari".to_string(),
            bundle_id: "com.apple.Safari".to_string(),
            window_title: String::new(),
            is_idle: false,
            timestamp: t1,
            project: None,
            detail: None,
        };
        let hb2 = Heartbeat {
            app_name: "Code".to_string(),
            bundle_id: "com.microsoft.VSCode".to_string(),
            window_title: String::new(),
            is_idle: false,
            timestamp: t2,
            project: None,
            detail: None,
        };

        store.record_heartbeat(hb1).unwrap();
        store.record_heartbeat(hb2).unwrap();

        let sessions = store
            .get_sessions(
                t1 - chrono::Duration::hours(1),
                t2 + chrono::Duration::hours(1),
            )
            .unwrap();

        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0].app_name, "Safari");
        assert_eq!(sessions[1].app_name, "Code");
    }

    #[test]
    fn same_app_beyond_merge_gap_creates_separate_sessions() {
        let store = test_store();
        let t1 = Utc::now();
        let t2 = t1 + chrono::Duration::seconds(15);

        let hb1 = Heartbeat {
            app_name: "Safari".to_string(),
            bundle_id: "com.apple.Safari".to_string(),
            window_title: String::new(),
            is_idle: false,
            timestamp: t1,
            project: None,
            detail: None,
        };
        let hb2 = Heartbeat {
            app_name: "Safari".to_string(),
            bundle_id: "com.apple.Safari".to_string(),
            window_title: String::new(),
            is_idle: false,
            timestamp: t2,
            project: None,
            detail: None,
        };

        store.record_heartbeat(hb1).unwrap();
        store.record_heartbeat(hb2).unwrap();

        let sessions = store
            .get_sessions(
                t1 - chrono::Duration::hours(1),
                t2 + chrono::Duration::hours(1),
            )
            .unwrap();

        assert_eq!(
            sessions.len(),
            2,
            "15s gap exceeds default 10s merge threshold"
        );
    }

    #[test]
    fn get_daily_summary_aggregates_sessions() {
        let store = test_store();
        let t1 = Utc::now();
        let t2 = t1 + chrono::Duration::seconds(5);
        let t3 = t2 + chrono::Duration::seconds(5);
        let t4 = t3 + chrono::Duration::seconds(5);

        store
            .record_heartbeat(Heartbeat {
                app_name: "Safari".to_string(),
                bundle_id: "com.apple.Safari".to_string(),
                window_title: String::new(),
                is_idle: false,
                timestamp: t1,
                project: None,
                detail: None,
            })
            .unwrap();
        store
            .record_heartbeat(Heartbeat {
                app_name: "Safari".to_string(),
                bundle_id: "com.apple.Safari".to_string(),
                window_title: String::new(),
                is_idle: false,
                timestamp: t2,
                project: None,
                detail: None,
            })
            .unwrap();
        store
            .record_heartbeat(Heartbeat {
                app_name: "Code".to_string(),
                bundle_id: "com.microsoft.VSCode".to_string(),
                window_title: String::new(),
                is_idle: false,
                timestamp: t3,
                project: None,
                detail: None,
            })
            .unwrap();
        store
            .record_heartbeat(Heartbeat {
                app_name: "Code".to_string(),
                bundle_id: "com.microsoft.VSCode".to_string(),
                window_title: String::new(),
                is_idle: false,
                timestamp: t4,
                project: None,
                detail: None,
            })
            .unwrap();

        let date = t1.format("%Y-%m-%d").to_string();
        let summary = store.get_daily_summary(&utc_day(&date)).unwrap();

        assert_eq!(summary.date, date);
        assert_eq!(summary.total_active_secs, 20);
        assert_eq!(summary.total_idle_secs, 0);
        assert_eq!(summary.apps.len(), 2);

        let safari = summary
            .apps
            .iter()
            .find(|a| a.app_name == "Safari")
            .unwrap();
        assert_eq!(safari.total_secs, 10);
        assert_eq!(safari.session_count, 1);

        let code = summary.apps.iter().find(|a| a.app_name == "Code").unwrap();
        assert_eq!(code.total_secs, 10);
        assert_eq!(code.session_count, 1);
    }

    #[test]
    fn idle_heartbeat_does_not_merge_with_active_session() {
        let store = test_store();
        let t1 = Utc::now();
        let t2 = t1 + chrono::Duration::seconds(5);
        let t3 = t2 + chrono::Duration::seconds(5);

        store
            .record_heartbeat(Heartbeat {
                app_name: "Safari".to_string(),
                bundle_id: "com.apple.Safari".to_string(),
                window_title: String::new(),
                is_idle: false,
                timestamp: t1,
                project: None,
                detail: None,
            })
            .unwrap();
        store
            .record_heartbeat(Heartbeat {
                app_name: "Safari".to_string(),
                bundle_id: "com.apple.Safari".to_string(),
                window_title: String::new(),
                is_idle: true,
                timestamp: t2,
                project: None,
                detail: None,
            })
            .unwrap();
        store
            .record_heartbeat(Heartbeat {
                app_name: "Safari".to_string(),
                bundle_id: "com.apple.Safari".to_string(),
                window_title: String::new(),
                is_idle: true,
                timestamp: t3,
                project: None,
                detail: None,
            })
            .unwrap();

        let sessions = store
            .get_sessions(
                t1 - chrono::Duration::hours(1),
                t3 + chrono::Duration::hours(1),
            )
            .unwrap();

        assert_eq!(sessions.len(), 2, "idle should not merge with active");
        assert!(!sessions[0].is_idle);
        assert!(sessions[1].is_idle);
        assert_eq!(sessions[0].duration_secs, 5);
        assert_eq!(sessions[1].duration_secs, 10);

        let date = t1.format("%Y-%m-%d").to_string();
        let summary = store.get_daily_summary(&utc_day(&date)).unwrap();
        assert_eq!(summary.total_active_secs, 5);
        assert_eq!(summary.total_idle_secs, 10);
    }

    #[test]
    fn excluded_apps_are_hidden_from_daily_summary() {
        let store = test_store();
        let t1 = Utc::now();
        let t2 = t1 + chrono::Duration::seconds(5);
        let t3 = t2 + chrono::Duration::seconds(15);
        let t4 = t3 + chrono::Duration::seconds(5);

        store
            .record_heartbeat(Heartbeat {
                app_name: "Safari".to_string(),
                bundle_id: "com.apple.Safari".to_string(),
                window_title: String::new(),
                is_idle: false,
                timestamp: t1,
                project: None,
                detail: None,
            })
            .unwrap();
        store
            .record_heartbeat(Heartbeat {
                app_name: "Safari".to_string(),
                bundle_id: "com.apple.Safari".to_string(),
                window_title: String::new(),
                is_idle: false,
                timestamp: t2,
                project: None,
                detail: None,
            })
            .unwrap();
        store
            .record_heartbeat(Heartbeat {
                app_name: "Code".to_string(),
                bundle_id: "com.microsoft.VSCode".to_string(),
                window_title: String::new(),
                is_idle: false,
                timestamp: t3,
                project: None,
                detail: None,
            })
            .unwrap();
        store
            .record_heartbeat(Heartbeat {
                app_name: "Code".to_string(),
                bundle_id: "com.microsoft.VSCode".to_string(),
                window_title: String::new(),
                is_idle: false,
                timestamp: t4,
                project: None,
                detail: None,
            })
            .unwrap();

        store
            .add_exclusion("com.apple.Safari", "Safari", None)
            .unwrap();

        let date = t1.format("%Y-%m-%d").to_string();
        let summary = store.get_daily_summary(&utc_day(&date)).unwrap();

        assert_eq!(summary.apps.len(), 1, "Safari should be excluded");
        assert_eq!(summary.apps[0].app_name, "Code");
        assert_eq!(
            summary.total_active_secs, 10,
            "only Code's 10s should count"
        );
        assert_eq!(summary.total_idle_secs, 0);
    }

    #[test]
    fn heartbeat_after_clock_steps_back_starts_a_new_session() {
        let store = test_store();
        let day = utc_day("2026-03-07");
        let first = day.start + Duration::hours(12);
        let earlier = first - Duration::seconds(6);

        let mut before_step = heartbeat("Terminal", "com.apple.Terminal");
        before_step.timestamp = first;
        let mut after_step = heartbeat("Terminal", "com.apple.Terminal");
        after_step.timestamp = earlier;
        store.record_heartbeat(before_step).unwrap();
        store.record_heartbeat(after_step).unwrap();

        let sessions = store.get_sessions(day.start, day.end).unwrap();
        assert_eq!(sessions.len(), 2);
        assert!(sessions.iter().all(|session| session.duration_secs > 0));
        assert_eq!(store.get_daily_summary(&day).unwrap().total_active_secs, 6);
    }

    #[test]
    fn single_heartbeat_creates_one_session() {
        let store = test_store();
        let hb = heartbeat("Safari", "com.apple.Safari");

        store.record_heartbeat(hb.clone()).unwrap();

        let now = Utc::now();
        let hour_ago = now - chrono::Duration::hours(1);
        let sessions = store.get_sessions(hour_ago, now).unwrap();

        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].app_name, "Safari");
        assert_eq!(sessions[0].bundle_id, "com.apple.Safari");
        assert!(!sessions[0].is_idle);
    }

    #[test]
    fn excluded_projects_hidden_from_daily_projects() {
        let store = test_store();
        let t1 = Utc::now();

        for i in 0..15 {
            store
                .record_heartbeat(Heartbeat {
                    app_name: "Code".to_string(),
                    bundle_id: "com.microsoft.VSCode".to_string(),
                    window_title: String::new(),
                    is_idle: false,
                    timestamp: t1 + chrono::Duration::seconds(15 * i),
                    project: Some("record".to_string()),
                    detail: None,
                })
                .unwrap();
        }

        for i in 0..15 {
            store
                .record_heartbeat(Heartbeat {
                    app_name: "Code".to_string(),
                    bundle_id: "com.microsoft.VSCode".to_string(),
                    window_title: String::new(),
                    is_idle: false,
                    timestamp: t1 + chrono::Duration::seconds(300 + 15 * i),
                    project: Some("noisy".to_string()),
                    detail: None,
                })
                .unwrap();
        }

        let date = t1.format("%Y-%m-%d").to_string();
        let projects = store.get_daily_projects(&utc_day(&date)).unwrap();
        assert_eq!(projects.len(), 2);

        store.add_project_exclusion("noisy", None).unwrap();

        let projects = store.get_daily_projects(&utc_day(&date)).unwrap();
        assert_eq!(projects.len(), 1, "excluded project should be hidden");
        assert_eq!(projects[0].project, "record");

        let all = store.get_all_projects().unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].0, "record");

        store.remove_project_exclusion("noisy").unwrap();
        let projects = store.get_daily_projects(&utc_day(&date)).unwrap();
        assert_eq!(
            projects.len(),
            2,
            "should reappear after removing exclusion"
        );
    }

    #[test]
    fn agent_scan_cursor_defaults_to_zero() {
        let store = test_store();
        assert_eq!(store.get_agent_scan_cursor().unwrap(), 0);
    }

    #[test]
    fn agent_scan_cursor_roundtrip() {
        let store = test_store();
        store.set_agent_scan_cursor(1700000000000).unwrap();
        assert_eq!(store.get_agent_scan_cursor().unwrap(), 1700000000000);
        store.set_agent_scan_cursor(1700000099000).unwrap();
        assert_eq!(store.get_agent_scan_cursor().unwrap(), 1700000099000);
    }

    #[test]
    fn upsert_agent_sessions_inserts_and_replaces() {
        use crate::agent::AgentWorkSlice;

        let store = test_store();
        let t1 = Utc::now();
        let t2 = t1 + chrono::Duration::seconds(60);
        let t3 = t2 + chrono::Duration::seconds(120);
        let t4 = t3 + chrono::Duration::seconds(60);

        let slices = vec![
            AgentWorkSlice {
                agent: "opencode".to_string(),
                project: "record".to_string(),
                session_ref: "ses_1".to_string(),
                started_at: t1,
                ended_at: t2,
                duration_secs: 60,
            },
            AgentWorkSlice {
                agent: "opencode".to_string(),
                project: "record".to_string(),
                session_ref: "ses_1".to_string(),
                started_at: t3,
                ended_at: t4,
                duration_secs: 60,
            },
        ];

        store.upsert_agent_sessions(&slices).unwrap();

        let date = t1.format("%Y-%m-%d").to_string();
        let summary = store.get_daily_agent_summary(&utc_day(&date)).unwrap();
        assert_eq!(summary.projects.len(), 1);
        assert_eq!(summary.projects[0].project, "record");
        assert_eq!(summary.projects[0].total_secs, 120);
        assert_eq!(summary.projects[0].session_count, 2);

        let new_slices = vec![AgentWorkSlice {
            agent: "opencode".to_string(),
            project: "record".to_string(),
            session_ref: "ses_1".to_string(),
            started_at: t1,
            ended_at: t4,
            duration_secs: 240,
        }];
        store.upsert_agent_sessions(&new_slices).unwrap();

        let summary = store.get_daily_agent_summary(&utc_day(&date)).unwrap();
        assert_eq!(
            summary.projects[0].session_count, 1,
            "old rows should be replaced"
        );
    }

    #[test]
    fn agent_summary_deduplicates_overlapping_sessions() {
        use crate::agent::AgentWorkSlice;

        let store = test_store();
        let t1 = Utc::now();

        let slices = vec![
            AgentWorkSlice {
                agent: "opencode".to_string(),
                project: "record".to_string(),
                session_ref: "ses_a".to_string(),
                started_at: t1,
                ended_at: t1 + chrono::Duration::seconds(100),
                duration_secs: 100,
            },
            AgentWorkSlice {
                agent: "opencode".to_string(),
                project: "record".to_string(),
                session_ref: "ses_b".to_string(),
                started_at: t1 + chrono::Duration::seconds(50),
                ended_at: t1 + chrono::Duration::seconds(150),
                duration_secs: 100,
            },
        ];

        store.upsert_agent_sessions(&slices).unwrap();

        let date = t1.format("%Y-%m-%d").to_string();
        let summary = store.get_daily_agent_summary(&utc_day(&date)).unwrap();
        assert_eq!(summary.projects.len(), 1);
        assert_eq!(
            summary.projects[0].total_secs, 150,
            "overlapping intervals should be deduped to 150s, not 200s"
        );
        assert_eq!(summary.total_agent_secs, 150);
    }

    #[test]
    fn agent_summary_sums_across_projects() {
        use crate::agent::AgentWorkSlice;

        let store = test_store();
        let t1 = Utc::now();

        let slices = vec![
            AgentWorkSlice {
                agent: "opencode".to_string(),
                project: "record".to_string(),
                session_ref: "ses_a".to_string(),
                started_at: t1,
                ended_at: t1 + chrono::Duration::seconds(100),
                duration_secs: 100,
            },
            AgentWorkSlice {
                agent: "opencode".to_string(),
                project: "buddy".to_string(),
                session_ref: "ses_b".to_string(),
                started_at: t1,
                ended_at: t1 + chrono::Duration::seconds(200),
                duration_secs: 200,
            },
        ];

        store.upsert_agent_sessions(&slices).unwrap();

        let date = t1.format("%Y-%m-%d").to_string();
        let summary = store.get_daily_agent_summary(&utc_day(&date)).unwrap();
        assert_eq!(summary.projects.len(), 2);
        assert_eq!(
            summary.total_agent_secs, 300,
            "different projects should sum: 100 + 200 = 300"
        );
        assert_eq!(
            summary.projects[0].project, "buddy",
            "sorted by total_secs desc"
        );
    }
}

#[cfg(test)]
mod properties {
    use super::*;
    use crate::agent::AgentWorkSlice;
    use proptest::prelude::*;
    use std::collections::{BTreeMap, BTreeSet};

    const APPS: [&str; 3] = [
        "com.apple.Safari",
        "com.microsoft.VSCode",
        "com.apple.Terminal",
    ];
    const PROJECTS: [&str; 3] = ["record", "keep", "agent-only"];
    const APP_PROJECTS: usize = 2;
    const DAY_LENGTHS_MINUTES: [i64; 7] = [
        20 * 60,
        23 * 60,
        23 * 60 + 30,
        24 * 60,
        24 * 60 + 30,
        25 * 60,
        28 * 60,
    ];

    type Spans = Vec<(DateTime<Utc>, DateTime<Utc>)>;

    #[derive(Debug, Clone)]
    struct Beat {
        step_secs: i64,
        app: usize,
        project: Option<usize>,
        idle: bool,
    }

    #[derive(Debug, Clone)]
    struct Calendar {
        first_start_offset_minutes: i64,
        day_lengths_minutes: Vec<i64>,
    }

    #[derive(Debug, Clone)]
    struct AgentWork {
        project: usize,
        start_offset_secs: i64,
        length_secs: i64,
        session: usize,
    }

    fn beat_strategy(min_step_secs: i64) -> impl Strategy<Value = Beat> {
        (
            min_step_secs..=25i64,
            0..APPS.len(),
            prop::option::of(0..APP_PROJECTS),
            prop::bool::weighted(0.1),
        )
            .prop_map(|(step_secs, app, project, idle)| Beat {
                step_secs,
                app,
                project,
                idle,
            })
    }

    fn calendar_strategy() -> impl Strategy<Value = Calendar> {
        (
            -14 * 60..=14 * 60i64,
            prop::collection::vec(prop::sample::select(DAY_LENGTHS_MINUTES.to_vec()), 3),
        )
            .prop_map(
                |(first_start_offset_minutes, day_lengths_minutes)| Calendar {
                    first_start_offset_minutes,
                    day_lengths_minutes,
                },
            )
    }

    fn agent_work_strategy() -> impl Strategy<Value = AgentWork> {
        (0..PROJECTS.len(), -3600..7200i64, 1..5400i64, 0..4usize).prop_map(
            |(project, start_offset_secs, length_secs, session)| AgentWork {
                project,
                start_offset_secs,
                length_secs,
                session,
            },
        )
    }

    fn property_store() -> SessionStore {
        SessionStore::new(
            Connection::open_in_memory().unwrap(),
            TrackerConfig::default(),
        )
        .unwrap()
    }

    fn build_days(calendar: &Calendar) -> Vec<DayRange> {
        let anchor = DateTime::parse_from_rfc3339("2026-03-07T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let mut start = anchor + Duration::minutes(calendar.first_start_offset_minutes);
        let mut days = Vec::new();
        for (index, length) in calendar.day_lengths_minutes.iter().enumerate() {
            let end = start + Duration::minutes(*length);
            days.push(DayRange {
                date: format!("2026-03-{:02}", 7 + index),
                start,
                end,
            });
            start = end;
        }
        days
    }

    fn first_beat_time(days: &[DayRange], beats: &[Beat]) -> DateTime<Utc> {
        let span_secs: i64 = beats.iter().map(|beat| beat.step_secs.max(0)).sum();
        days[0].end - Duration::seconds(span_secs / 2)
    }

    fn record_beats(store: &SessionStore, beats: &[Beat], first: DateTime<Utc>) -> Vec<Heartbeat> {
        let mut timestamp = first;
        let mut recorded = Vec::new();
        for beat in beats {
            timestamp += Duration::seconds(beat.step_secs);
            let heartbeat = Heartbeat {
                app_name: APPS[beat.app].to_string(),
                bundle_id: APPS[beat.app].to_string(),
                window_title: String::new(),
                is_idle: beat.idle,
                timestamp,
                project: beat.project.map(|index| PROJECTS[index].to_string()),
                detail: None,
            };
            store.record_heartbeat(heartbeat.clone()).unwrap();
            recorded.push(heartbeat);
        }
        recorded
    }

    fn record_agent_work(store: &SessionStore, work: &[AgentWork], first: DateTime<Utc>) {
        let slices: Vec<AgentWorkSlice> = work
            .iter()
            .map(|item| {
                let started_at = first + Duration::seconds(item.start_offset_secs);
                AgentWorkSlice {
                    agent: "opencode".to_string(),
                    project: PROJECTS[item.project].to_string(),
                    session_ref: format!("ses_{}", item.session),
                    started_at,
                    ended_at: started_at + Duration::seconds(item.length_secs),
                    duration_secs: item.length_secs,
                }
            })
            .collect();
        store.upsert_agent_sessions(&slices).unwrap();
    }

    fn all_sessions(store: &SessionStore) -> Vec<AppSession> {
        let mut statement = store
            .conn
            .prepare(
                "SELECT id, app_name, bundle_id, window_title, started_at, ended_at, duration_secs, is_idle, metadata, project, detail
                 FROM app_sessions ORDER BY id ASC",
            )
            .unwrap();
        let rows = statement
            .query_map([], SessionStore::row_to_session)
            .unwrap();
        rows.collect::<rusqlite::Result<Vec<_>>>().unwrap()
    }

    fn all_agent_intervals(store: &SessionStore) -> Vec<(String, DateTime<Utc>, DateTime<Utc>)> {
        let mut statement = store
            .conn
            .prepare("SELECT project, started_at, ended_at FROM agent_sessions")
            .unwrap();
        let rows = statement
            .query_map([], |row| {
                let started: String = row.get(1)?;
                let ended: String = row.get(2)?;
                Ok((
                    row.get(0)?,
                    DateTime::parse_from_rfc3339(&started)
                        .unwrap()
                        .with_timezone(&Utc),
                    DateTime::parse_from_rfc3339(&ended)
                        .unwrap()
                        .with_timezone(&Utc),
                ))
            })
            .unwrap();
        rows.collect::<rusqlite::Result<Vec<_>>>().unwrap()
    }

    fn overlap_secs(
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        range_start: DateTime<Utc>,
        range_end: DateTime<Utc>,
    ) -> i64 {
        (end.min(range_end) - start.max(range_start))
            .num_seconds()
            .max(0)
    }

    fn merged_overlap_secs(
        intervals: &[(DateTime<Utc>, DateTime<Utc>)],
        range_start: DateTime<Utc>,
        range_end: DateTime<Utc>,
    ) -> i64 {
        let mut clipped: Vec<_> = intervals
            .iter()
            .map(|(start, end)| ((*start).max(range_start), (*end).min(range_end)))
            .filter(|(start, end)| end > start)
            .collect();
        clipped.sort();
        let mut covered_secs = 0;
        let mut covered_until: Option<DateTime<Utc>> = None;
        for (start, end) in clipped {
            let counted_from = match covered_until {
                Some(until) => start.max(until),
                None => start,
            };
            if end > counted_from {
                covered_secs += (end - counted_from).num_seconds();
                covered_until = Some(end);
            }
        }
        covered_secs
    }

    fn excluded_projects(mask: u8) -> BTreeSet<String> {
        PROJECTS
            .iter()
            .enumerate()
            .filter(|(index, _)| mask & (1 << index) != 0)
            .map(|(_, project)| project.to_string())
            .collect()
    }

    fn stored_rows(store: &SessionStore) -> String {
        let mut agent_statement = store
            .conn
            .prepare(
                "SELECT id, agent, project, session_ref, started_at, ended_at, duration_secs
                 FROM agent_sessions ORDER BY id ASC",
            )
            .unwrap();
        let agent_rows: Vec<(i64, String, String, String, String, String, i64)> = agent_statement
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        let settings: (String, String, String) = store
            .conn
            .query_row(
                "SELECT
                    (SELECT COALESCE(GROUP_CONCAT(id || ':' || quote(name) || ':' || quote(color) || ':' || quote(initials) || ':' || quote(emoji), ','), '') FROM spaces),
                    (SELECT COALESCE(GROUP_CONCAT(space_id || ':' || project, ','), '') FROM space_projects),
                    (SELECT COALESCE(GROUP_CONCAT(quote(project) || ':' || quote(expires_at), ','), '') FROM project_exclusions)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        format!(
            "{:?}\n{:?}\n{:?}",
            all_sessions(store),
            agent_rows,
            settings
        )
    }

    fn query_snapshot(store: &SessionStore, days: &[DayRange]) -> String {
        let mut snapshot = String::new();
        for day in days {
            let mut summary = store.get_daily_summary(day).unwrap();
            summary
                .apps
                .sort_by(|left, right| left.bundle_id.cmp(&right.bundle_id));
            let mut projects = store.get_daily_projects(day).unwrap();
            projects.sort_by(|left, right| left.project.cmp(&right.project));
            let mut agents = store.get_daily_agent_summary(day).unwrap();
            agents
                .projects
                .sort_by(|left, right| left.project.cmp(&right.project));
            let mut spaces = store.get_daily_spaces(day).unwrap();
            for space in &mut spaces {
                space
                    .projects
                    .sort_by(|left, right| left.project.cmp(&right.project));
            }
            spaces.sort_by_key(|space| space.space.as_ref().map(|value| value.id));
            let mut app_detail = Vec::new();
            for app in APPS {
                app_detail.push(format!(
                    "{:?}{:?}",
                    store.get_app_sessions(day, app).unwrap(),
                    store.get_app_projects(day, app).unwrap()
                ));
            }
            snapshot.push_str(&format!(
                "{summary:?}\n{projects:?}\n{agents:?}\n{spaces:?}\n{app_detail:?}\n"
            ));
        }
        snapshot.push_str(&format!("{:?}\n", store.get_all_projects().unwrap()));
        snapshot
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        #[test]
        fn day_totals_split_sessions_at_local_day_boundaries(
            beats in prop::collection::vec(beat_strategy(1), 1..300),
            calendar in calendar_strategy(),
        ) {
            let store = property_store();
            let days = build_days(&calendar);
            record_beats(&store, &beats, first_beat_time(&days, &beats));
            let boundary = days[1].end;
            let straddle = [Beat { step_secs: 0, app: 0, project: None, idle: false }, Beat { step_secs: 6, app: 0, project: None, idle: false }];
            record_beats(&store, &straddle, boundary - Duration::seconds(3));
            let sessions = all_sessions(&store);
            prop_assert!(sessions.iter().any(|session| session.started_at < boundary && session.ended_at > boundary));

            let mut days_total = 0;
            for day in &days {
                let summary = store.get_daily_summary(day).unwrap();
                let mut expected_active = 0;
                let mut expected_idle = 0;
                for session in &sessions {
                    let secs = overlap_secs(session.started_at, session.ended_at, day.start, day.end);
                    if session.is_idle {
                        expected_idle += secs;
                    } else {
                        expected_active += secs;
                    }
                }
                prop_assert_eq!(summary.total_active_secs, expected_active, "active on {}", day.date);
                prop_assert_eq!(summary.total_idle_secs, expected_idle, "idle on {}", day.date);
                let apps_total: i64 = summary.apps.iter().map(|app| app.total_secs).sum();
                prop_assert_eq!(apps_total, summary.total_active_secs);
                let shown = summary.total_active_secs + summary.total_idle_secs;
                prop_assert!(shown >= 0);
                prop_assert!(shown <= (day.end - day.start).num_seconds());
                days_total += shown;
            }
            let sessions_total: i64 = sessions.iter().map(|session| session.duration_secs).sum();
            prop_assert_eq!(days_total, sessions_total);
        }

        #[test]
        fn each_session_holds_only_matching_heartbeats(
            beats in prop::collection::vec(beat_strategy(1), 1..300),
        ) {
            let store = property_store();
            let first = DateTime::parse_from_rfc3339("2026-03-07T12:00:00Z").unwrap().with_timezone(&Utc);
            let heartbeats = record_beats(&store, &beats, first);
            let sessions = all_sessions(&store);
            for pair in sessions.windows(2) {
                prop_assert!(pair[0].ended_at <= pair[1].started_at, "sessions overlap: {:?}", pair);
            }
            for heartbeat in &heartbeats {
                let holders: Vec<&AppSession> = sessions
                    .iter()
                    .filter(|session| heartbeat.timestamp > session.started_at && heartbeat.timestamp <= session.ended_at)
                    .collect();
                prop_assert_eq!(holders.len(), 1, "heartbeat at {} held by {:?}", heartbeat.timestamp, holders);
                prop_assert_eq!(&heartbeat.bundle_id, &holders[0].bundle_id);
                prop_assert_eq!(&heartbeat.project, &holders[0].project);
                prop_assert_eq!(heartbeat.is_idle, holders[0].is_idle);
            }
        }

        #[test]
        fn project_views_respect_exclusions_and_agent_time(
            beats in prop::collection::vec(beat_strategy(1), 1..300),
            work in prop::collection::vec(agent_work_strategy(), 0..8),
            calendar in calendar_strategy(),
            exclusion_mask in 0u8..8,
        ) {
            let store = property_store();
            let days = build_days(&calendar);
            let first = first_beat_time(&days, &beats);
            record_beats(&store, &beats, first);
            record_agent_work(&store, &work, first);
            let excluded = excluded_projects(exclusion_mask);
            for project in &excluded {
                store.add_project_exclusion(project, None).unwrap();
            }
            let sessions = all_sessions(&store);
            let agent_intervals = all_agent_intervals(&store);

            let mut all_time: BTreeMap<String, Spans> = BTreeMap::new();
            let mut focus_time: BTreeMap<String, Spans> = BTreeMap::new();
            for session in sessions.iter().filter(|session| !session.is_idle) {
                if let Some(project) = &session.project {
                    all_time.entry(project.clone()).or_default().push((session.started_at, session.ended_at));
                    focus_time.entry(project.clone()).or_default().push((session.started_at, session.ended_at));
                }
            }
            for (project, start, end) in &agent_intervals {
                all_time.entry(project.clone()).or_default().push((*start, *end));
            }

            for day in &days {
                let summary = store.get_daily_summary(day).unwrap();
                let projects = store.get_daily_projects(day).unwrap();
                let agents = store.get_daily_agent_summary(day).unwrap();
                let mut active_sum = 0;
                for project in &projects {
                    prop_assert!(!excluded.contains(&project.project), "excluded {} shown", project.project);
                    prop_assert!(project.total_secs <= (day.end - day.start).num_seconds());
                    prop_assert_eq!(project.total_secs, project.active_secs + project.agent_secs);
                    active_sum += project.active_secs;
                }
                prop_assert!(active_sum <= summary.total_active_secs);
                for project in &agents.projects {
                    prop_assert!(!excluded.contains(&project.project), "excluded agent {} shown", project.project);
                }
                for (project, intervals) in &all_time {
                    if excluded.contains(project) {
                        continue;
                    }
                    let expected = merged_overlap_secs(intervals, day.start, day.end);
                    let shown = projects.iter().find(|item| &item.project == project);
                    if expected >= 60 {
                        let focus = focus_time.get(project).map(|intervals| merged_overlap_secs(intervals, day.start, day.end)).unwrap_or(0);
                        let shown_split = shown.map(|item| (item.total_secs, item.active_secs, item.agent_secs));
                        prop_assert_eq!(shown_split, Some((expected, focus, expected - focus)), "{} on {}", project, day.date);
                    } else {
                        prop_assert!(shown.is_none());
                    }
                }
            }

            let picker = store.get_all_projects().unwrap();
            for (project, intervals) in &all_time {
                let expected = merged_overlap_secs(intervals, DateTime::<Utc>::MIN_UTC, DateTime::<Utc>::MAX_UTC);
                let shown = picker.iter().find(|(name, _)| name == project).map(|(_, secs)| *secs);
                if excluded.contains(project) || expected < 60 {
                    prop_assert_eq!(shown, None, "{} in picker", project);
                } else {
                    prop_assert_eq!(shown, Some(expected), "{} in picker", project);
                }
            }
        }

        #[test]
        fn csv_export_matches_daily_project_views(
            beats in prop::collection::vec(beat_strategy(1), 1..300),
            work in prop::collection::vec(agent_work_strategy(), 0..8),
            calendar in calendar_strategy(),
        ) {
            let store = property_store();
            let days = build_days(&calendar);
            let first = first_beat_time(&days, &beats);
            record_beats(&store, &beats, first);
            record_agent_work(&store, &work, first);
            let space = store.create_space("Work", "#000000", "WK", None).unwrap();
            let other_space = store.create_space("Home", "#ffffff", "HM", None).unwrap();
            let space_projects = [PROJECTS[0], PROJECTS[2]];
            for project in space_projects {
                store.add_project_to_space(space.id, project).unwrap();
            }
            store.add_project_to_space(other_space.id, PROJECTS[1]).unwrap();

            let csv = store.export_space_csv(space.id, &days).unwrap();
            let mut csv_lines = csv.lines();
            prop_assert_eq!(csv_lines.next(), Some("date,project,active_secs,agent_secs,total_secs,session_count"));
            let mut exported: Vec<&str> = csv_lines.collect();
            exported.sort();
            let mut expected = Vec::new();
            for day in &days {
                let projects = store.get_daily_projects(day).unwrap();
                let spaces = store.get_daily_spaces(day).unwrap();
                for (space_id, names) in [(space.id, space_projects.to_vec()), (other_space.id, vec![PROJECTS[1]])] {
                    let space_total: i64 = spaces
                        .iter()
                        .filter(|usage| usage.space.as_ref().map(|value| value.id) == Some(space_id))
                        .map(|usage| usage.total_secs)
                        .sum();
                    let projects_total: i64 = projects
                        .iter()
                        .filter(|project| names.contains(&project.project.as_str()))
                        .map(|project| project.total_secs)
                        .sum();
                    prop_assert_eq!(space_total, projects_total);
                }
                for name in space_projects {
                    match projects.iter().find(|project| project.project == name) {
                        Some(project) => expected.push(format!(
                            "{},{},{},{},{},{}",
                            day.date, name, project.active_secs, project.agent_secs, project.total_secs, project.session_count
                        )),
                        None => expected.push(format!("{},{},0,0,0,0", day.date, name)),
                    }
                }
            }
            expected.sort();
            prop_assert_eq!(exported, expected);
        }

        #[test]
        fn live_counter_only_shows_on_today_for_a_tracked_app(
            beats in prop::collection::vec(beat_strategy(1), 1..100),
            live_app in 0..APPS.len(),
            expires_in_secs in -30..30i64,
            today_started_secs_ago in 1..86_000i64,
        ) {
            let mut store = property_store();
            let now = Utc::now();
            let today_start = now - Duration::seconds(today_started_secs_ago);
            let yesterday = DayRange { date: "yesterday".to_string(), start: today_start - Duration::days(1), end: today_start };
            let today = DayRange { date: "today".to_string(), start: today_start, end: today_start + Duration::days(1) };
            let tomorrow = DayRange { date: "tomorrow".to_string(), start: today.end, end: today.end + Duration::days(1) };
            let live_bundle = APPS[live_app].to_string();
            let seen_on = |day: &DayRange| {
                let mut seen = Heartbeat {
                    app_name: live_bundle.clone(),
                    bundle_id: live_bundle.clone(),
                    window_title: String::new(),
                    is_idle: false,
                    timestamp: day.start + Duration::hours(12),
                    project: None,
                    detail: None,
                };
                store.record_heartbeat(seen.clone()).unwrap();
                seen.timestamp += Duration::seconds(5);
                store.record_heartbeat(seen).unwrap();
            };
            seen_on(&yesterday);
            let span: i64 = beats.iter().map(|beat| beat.step_secs).sum();
            record_beats(&store, &beats, now - Duration::seconds(span + 2));
            seen_on(&tomorrow);

            store.set_live_activity(Some(LiveActivity {
                bundle_id: live_bundle.clone(),
                expires_at: now + Duration::hours(1),
            }));
            for other_day in [&yesterday, &tomorrow] {
                let summary = store.get_daily_summary(other_day).unwrap();
                prop_assert!(summary.apps.iter().any(|app| app.bundle_id == live_bundle));
                prop_assert!(summary.live_activity.is_none(), "live counter on {}", other_day.date);
            }

            let expires_at = now + Duration::seconds(expires_in_secs);
            store.set_live_activity(Some(LiveActivity {
                bundle_id: live_bundle.clone(),
                expires_at,
            }));
            let summary = store.get_daily_summary(&today).unwrap();
            let tracked = summary.apps.iter().any(|app| app.bundle_id == live_bundle);
            let checked_at = Utc::now();
            if !tracked || expires_at <= now {
                prop_assert!(summary.live_activity.is_none());
            }
            if tracked && expires_at > checked_at {
                prop_assert!(summary.live_activity.is_some());
            }
        }

        #[test]
        fn day_indexes_and_upgrade_from_v0_3_1_change_no_result(
            beats in prop::collection::vec(beat_strategy(1), 1..300),
            work in prop::collection::vec(agent_work_strategy(), 0..8),
            calendar in calendar_strategy(),
            exclusion_mask in 0u8..8,
        ) {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("record.db");
            let days = build_days(&calendar);
            let first = first_beat_time(&days, &beats);
            let (with_indexes, rows_before) = {
                let store = SessionStore::new(Connection::open(&path).unwrap(), TrackerConfig::default()).unwrap();
                record_beats(&store, &beats, first);
                record_agent_work(&store, &work, first);
                for project in excluded_projects(exclusion_mask) {
                    store.add_project_exclusion(&project, None).unwrap();
                }
                let space = store.create_space("Work", "#000000", "WK", Some("W")).unwrap();
                store.add_project_to_space(space.id, PROJECTS[0]).unwrap();
                let snapshot = query_snapshot(&store, &days);
                store.conn.execute_batch(
                    "DROP INDEX idx_sessions_idle_ended;
                     DROP INDEX idx_agent_sessions_ended;
                     DROP INDEX idx_sessions_project_idle_ended;",
                ).unwrap();
                prop_assert_eq!(&query_snapshot(&store, &days), &snapshot);
                (snapshot, stored_rows(&store))
            };

            let reopened = SessionStore::new(Connection::open(&path).unwrap(), TrackerConfig::default()).unwrap();
            let index_count: i64 = reopened.conn.query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name IN
                 ('idx_sessions_idle_ended', 'idx_agent_sessions_ended', 'idx_sessions_project_idle_ended')",
                [],
                |row| row.get(0),
            ).unwrap();
            prop_assert_eq!(index_count, 3);
            prop_assert_eq!(stored_rows(&reopened), rows_before);
            prop_assert_eq!(query_snapshot(&reopened, &days), with_indexes);
        }

        #[test]
        fn clock_changes_never_make_time_negative(
            beats in prop::collection::vec(beat_strategy(-60), 1..300),
            calendar in calendar_strategy(),
        ) {
            let store = property_store();
            let days = build_days(&calendar);
            record_beats(&store, &beats, first_beat_time(&days, &beats));
            for session in all_sessions(&store) {
                prop_assert!(session.duration_secs >= 0, "negative session {:?}", session);
                prop_assert!(session.ended_at >= session.started_at, "reversed session {:?}", session);
            }
            for day in &days {
                let summary = store.get_daily_summary(day).unwrap();
                prop_assert!(summary.total_active_secs >= 0, "negative day {:?}", summary);
                prop_assert!(summary.total_idle_secs >= 0, "negative idle {:?}", summary);
            }
        }
    }
}

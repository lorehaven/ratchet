use std::ops::Range;
use std::path::PathBuf;

/// The exact bytes of one version in one file. Usages that share a site (a property, a catalog `version.ref`)
/// can only move together.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Site {
    pub file: PathBuf,
    pub start: usize,
    pub end: usize,
    pub text: String,
}

impl Site {
    #[must_use]
    pub fn new(file: PathBuf, span: Range<usize>, text: impl Into<String>) -> Self {
        Self {
            file,
            start: span.start,
            end: span.end,
            text: text.into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Build {
    Maven,
    Gradle,
    Docker,
}

/// What is particular to a Docker image usage. `group` holds the image name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image {
    /// The name Renovate gives the kind of file: `dockerfile`, `docker-compose`, ...
    pub manager: &'static str,
    /// The parts of the tag around the site, as in `${VERSION}-alpine`.
    pub prefix: String,
    pub suffix: String,
}

/// One declared library, plugin, parent POM or image and the place its version is written.
#[derive(Debug, Clone)]
pub struct Usage {
    pub group: String,
    pub artifact: String,
    pub build: Build,
    /// Set for Gradle plugins declared by id.
    pub plugin_id: Option<String>,
    pub declared_in: PathBuf,
    pub site: Site,
    /// The property, variable or catalog entry the version goes through.
    pub via: Option<String>,
    /// Set for Docker images.
    pub image: Option<Image>,
}

impl Usage {
    #[must_use]
    pub fn coordinate(&self) -> String {
        if self.image.is_some() {
            self.group.clone()
        } else {
            format!("{}:{}", self.group, self.artifact)
        }
    }

    #[must_use]
    pub fn display_name(&self) -> String {
        if self.image.is_some() {
            return format!("image {}", self.group);
        }
        self.plugin_id
            .as_ref()
            .map_or_else(|| self.coordinate(), |id| format!("plugin {id}"))
    }
}

/// A declaration that was found but cannot be updated, with the reason.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Skipped {
    pub file: PathBuf,
    pub name: String,
    pub reason: String,
}

/// A repository named by a project file; it is only asked about artifacts declared under `scope`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectRepo {
    pub id: Option<String>,
    pub url: String,
    pub scope: PathBuf,
}

#[derive(Debug, Default)]
pub struct Scan {
    pub usages: Vec<Usage>,
    pub skipped: Vec<Skipped>,
    pub repos: Vec<ProjectRepo>,
    pub warnings: Vec<String>,
    pub files: usize,
}

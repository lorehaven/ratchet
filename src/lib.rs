//! Ratchet: finds newer releases of the libraries, plugins and Docker images a Maven or Gradle project declares
//! and writes them back into its files, touching nothing but the version text.

pub mod apply;
pub mod docker;
pub mod export;
pub mod fetch;
pub mod gradle;
pub mod maven;
pub mod model;
pub mod plan;
pub mod projects;
pub mod renovate;
pub mod repo;
pub mod report;
pub mod scan;
pub mod version;
pub mod xml;

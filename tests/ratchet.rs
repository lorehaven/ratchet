use quench_test::mock::matchers::{basic_auth, header, path, path_regex, query_param};
use quench_test::mock::{Mock, MockServer, ResponseTemplate};
use quench_test::test;
use ratchet::docker::{self, registry::Auth, tag};
use ratchet::export::{self, Format, Totals};
use ratchet::model::{Scan, Site, Usage};
use ratchet::plan::{self, Options, Plan};
use ratchet::renovate::{Config, Constraint, json5_to_json};
use ratchet::repo::{Settings, origin};
use ratchet::version::{self, Level};
use ratchet::{apply, projects, scan};
use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering as Atomic};

/// A scratch directory that removes itself.
struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "ratchet-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Atomic::Relaxed)
        ));
        std::fs::create_dir_all(&path).unwrap();
        Self(path.canonicalize().unwrap())
    }

    fn write(&self, name: &str, content: &str) -> PathBuf {
        let path = self.0.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, content).unwrap();
        path
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.0.join(name)).unwrap()
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).ok();
    }
}

/// `coordinate version file` for every usage.
fn found(scan: &Scan, base: &Path) -> BTreeSet<String> {
    scan.usages
        .iter()
        .map(|u| {
            format!(
                "{} {} {}",
                u.coordinate(),
                u.site.text,
                u.site.file.strip_prefix(base).unwrap().display()
            )
        })
        .collect()
}

fn set(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(ToString::to_string).collect()
}

// The ordering was also compared with Maven's ComparableVersion on 150,000 pairs of real versions.
#[test]
fn orders_versions_like_maven() {
    let ascending = [
        "1.0-alpha-1",
        "1.0-beta1",
        "1.0-M1",
        "1.0-rc1",
        "1.0-SNAPSHOT",
        "1.0",
        "1.0-sp1",
        "1.0-jre",
        "1.0.1",
        "1.2",
        "1.10",
        "2.0.0.Final",
        "20040616",
    ];
    for pair in ascending.windows(2) {
        assert_eq!(
            version::compare(pair[0], pair[1]),
            Ordering::Less,
            "{pair:?}"
        );
        assert_eq!(
            version::compare(pair[1], pair[0]),
            Ordering::Greater,
            "{pair:?}"
        );
    }
    for (a, b) in [
        ("1", "1.0.0"),
        ("1.0.Final", "1.0"),
        ("1.0-ga", "1"),
        ("1.0-CR1", "1.0-rc1"),
    ] {
        assert_eq!(version::compare(a, b), Ordering::Equal, "{a} {b}");
    }
}

#[test]
fn upgrades_stay_within_variant_and_stability() {
    let up = |a, b| version::is_upgrade(a, b, false);
    assert!(up("31.0-jre", "33.0.0-jre"));
    assert!(!up("31.0-jre", "33.0.0-android"));
    assert!(!up("2.4-groovy-4.0", "2.5-groovy-5.0"));
    assert!(up("9.4.43.v20210629", "9.4.58.v20250814"));
    assert!(up("3.13.0.Final", "3.15.6.Final"));
    assert!(!up("1.0", "2.0-M1"));
    assert!(!up("1.0", "1.1-rc.1"));
    assert!(version::is_upgrade("1.0", "2.0-M1", true));
    assert!(up("1.4.0-alpha07", "1.4.0-rc01"));
    assert!(up("1.4.0-alpha07", "1.4.0"));
    assert!(!up("1.4.0-alpha07", "1.5.0-alpha01"));
    assert!(!version::is_upgrade("1.0.0-alpha1", "1.0.0-SNAPSHOT", true));
    assert!(!up("3.2.1", "20040616"));
    assert!(!up("2.0", "1.9"));
}

#[test]
fn sizes_steps() {
    assert_eq!(version::level("1.2.3", "1.2.4"), Level::Patch);
    assert_eq!(version::level("1.2.3", "1.3"), Level::Minor);
    assert_eq!(version::level("1.2.3", "2"), Level::Major);
    assert_eq!(version::level("1.2", "1.2.1"), Level::Patch);
}

#[test]
fn reads_maven_properties_where_they_are_defined() {
    let dir = Dir::new();
    dir.write(
        "pom.xml",
        r"<project><groupId>g</groupId><artifactId>root</artifactId><version>1</version>
        <properties><a.version>1.0</a.version><alias>${a.version}</alias></properties>
        <!-- <dependency><groupId>no</groupId><artifactId>no</artifactId><version>1</version></dependency> -->
        <dependencies>
          <dependency><groupId>x</groupId><artifactId>a</artifactId><version>${alias}</version></dependency>
          <dependency><groupId>x</groupId><artifactId>mixed</artifactId><version>${a.version}-x</version></dependency>
          <dependency><groupId>x</groupId><artifactId>missing</artifactId><version>${nowhere}</version></dependency>
          <dependency><groupId>x</groupId><artifactId>managed</artifactId></dependency>
        </dependencies>
        <build><plugins><plugin><artifactId>maven-jar-plugin</artifactId><version>3.0</version></plugin></plugins></build>
        </project>",
    );
    dir.write(
        "child/pom.xml",
        r"<project><parent><groupId>g</groupId><artifactId>root</artifactId><version>1</version></parent>
        <artifactId>child</artifactId><properties><a.version>2.0</a.version></properties>
        <dependencies><dependency><groupId>g</groupId><artifactId>root</artifactId><version>1</version></dependency></dependencies>
        </project>",
    );
    dir.write("src/test/resources/pom.xml", "<not a pom");
    let scan = scan::scan(&dir.0).unwrap();
    assert_eq!(
        found(&scan, &dir.0),
        set(&[
            "x:a 1.0 pom.xml",
            // The child inherits the dependency and overrides the property behind it.
            "x:a 2.0 child/pom.xml",
            "org.apache.maven.plugins:maven-jar-plugin 3.0 pom.xml",
        ])
    );
    let skipped: BTreeSet<&str> = scan.skipped.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(skipped, BTreeSet::from(["x:mixed", "x:missing"]));
    assert!(scan.warnings.is_empty(), "{:?}", scan.warnings);
}

#[test]
fn reads_gradle_declarations() {
    let dir = Dir::new();
    dir.write(
        "settings.gradle.kts",
        r#"pluginManagement {
            val resolver = extra["resolver"] as String
            repositories { maven { url = uri("https://one.example/maven") }; google() }
            plugins { id("org.resolver") version resolver }
        }"#,
    );
    dir.write(
        "gradle.properties",
        "# versions\nresolver=1.0.0\nlibVersion = 2.0\n",
    );
    dir.write(
        "buildSrc/src/main/kotlin/Versions.kt",
        "object Versions { const val JUPITER = \"5.0.0\" }",
    );
    dir.write(
        "app/build.gradle",
        r#"/* implementation 'no:comment:1.0' */
        plugins { id 'org.some' version '3.0' }
        ext { okVersion = '4.0' }
        repositories { maven { url 'https://two.example/' } }
        dependencies {
            implementation 'a.b:single:1.0'
            implementation "a.b:braced:${okVersion}"
            implementation "a.b:plain:$libVersion"
            testImplementation("a.b:object:${Versions.JUPITER}")
            implementation group: 'a.b', name: 'mapped', version: '6.0'
            implementation 'a.b:managed'
            implementation 'a.b:dynamic:1.+'
            implementation project(':core')
            url "jdbc:db:5432"
        }"#,
    );
    dir.write(
        "gradle/libs.versions.toml",
        "[versions]\nk = \"7.0\"\nr = { prefer = \"8.0\" }\n\n[libraries]\n\
         one = { module = \"c:one\", version.ref = \"k\" }\n\
         two = { group = \"c\", name = \"two\", version.ref = \"r\" }\n\
         three = \"c:three:9.0\" # comment\n\n[libraries.four]\nmodule = \"c:four\"\nversion = \"10.0\"\n\n\
         [bundles]\nall = [\n  \"one\",\n]\n\n[plugins]\np = { id = \"c.plugin\", version.ref = \"k\" }\n",
    );
    let scan = scan::scan(&dir.0).unwrap();
    let catalog = "gradle/libs.versions.toml";
    assert_eq!(
        found(&scan, &dir.0),
        set(&[
            "org.resolver:org.resolver.gradle.plugin 1.0.0 gradle.properties",
            "org.some:org.some.gradle.plugin 3.0 app/build.gradle",
            "a.b:single 1.0 app/build.gradle",
            "a.b:braced 4.0 app/build.gradle",
            "a.b:plain 2.0 gradle.properties",
            "a.b:object 5.0.0 buildSrc/src/main/kotlin/Versions.kt",
            "a.b:mapped 6.0 app/build.gradle",
            &format!("c:one 7.0 {catalog}"),
            &format!("c:two 8.0 {catalog}"),
            &format!("c:three 9.0 {catalog}"),
            &format!("c:four 10.0 {catalog}"),
            &format!("c.plugin:c.plugin.gradle.plugin 7.0 {catalog}"),
        ])
    );
    assert_eq!(scan.skipped.len(), 1, "{:?}", scan.skipped);
    let repositories: BTreeSet<&str> = scan.repos.iter().map(|r| r.url.as_str()).collect();
    assert!(repositories.contains("https://one.example/maven"));
    assert!(repositories.contains("https://two.example/"));
    assert!(scan.warnings.is_empty(), "{:?}", scan.warnings);
}

#[test]
fn parses_allowed_versions() {
    let allows = |c: &str, v: &str| Constraint::parse(c).unwrap().allows(v);
    assert!(allows("<3.0.0", "2.7.18"));
    assert!(!allows("<3.0.0", "3.0.0"));
    assert!(allows(">= 1.0 <2 || 4.x", "4.9"));
    assert!(!allows(">= 1.0 <2 || 4.x", "5.0"));
    assert!(allows("[1.0,2.0)", "1.0"));
    assert!(!allows("(,2.0]", "2.1"));
    assert!(allows("!/-jre$/", "1.0"));
    assert!(Constraint::parse("~> 1.0").is_err());
}

fn usage(group: &str, artifact: &str, dir: &Path) -> Usage {
    Usage {
        group: group.to_string(),
        artifact: artifact.to_string(),
        build: ratchet::model::Build::Maven,
        plugin_id: None,
        declared_in: dir.join("pom.xml"),
        site: Site::new(dir.join("pom.xml"), 0..1, "1"),
        via: None,
        image: None,
    }
}

#[test]
fn applies_renovate_rules_and_presets() {
    let json = json5_to_json("{ // c\n a: 'it\\'s \"x\"', /* c */ \"b\": [1, true,], }");
    assert_eq!(json, r#"{"a":"it's \"x\"","b":[1,true]}"#);

    let dir = Dir::new();
    dir.write(
        "presets/base.json5",
        "{ packageRules: [{ matchPackagePrefixes: ['org.pinned:'], allowedVersions: '<2' }] }",
    );
    let file = dir.write(
        "renovate.json5",
        r#"{ extends: ["local>team/bot:base.json5", "config:base"], ignoreDeps: ["org.skip:me"],
            packageRules: [
              { matchPackageNames: ["/^io.off/"], enabled: false },
              { matchUpdateTypes: ["major"], enabled: false },
              { matchSourceUrls: ["x"], enabled: false },
            ] }"#,
    );
    let mut warnings = BTreeSet::new();
    let config = Config::load(&file, &dir.0, Some(&dir.0.join("presets")), &mut warnings);
    let pinned = usage("org.pinned", "a", &dir.0);
    assert!(config.allows(&pinned, "1.5", Level::Minor));
    assert!(!config.allows(&pinned, "2.0", Level::Minor));
    assert!(!config.allows(&usage("io.off", "a", &dir.0), "1.1", Level::Minor));
    let other = usage("org.other", "a", &dir.0);
    assert!(config.allows(&other, "1.1", Level::Minor));
    assert!(!config.allows(&other, "2.0", Level::Major));
    assert!(config.excluded(&usage("org.skip", "me", &dir.0)).is_some());
    assert_eq!(warnings.len(), 1, "{warnings:?}");
}

#[test]
fn credentials_stay_with_their_origin() {
    assert_eq!(
        origin("HTTPS://Repo.Example:443/x").as_deref(),
        Some("https://repo.example")
    );
    assert_eq!(origin("https://repo.example@evil.example/"), None);
    let dir = Dir::new();
    let file = dir.write(
        "settings.xml",
        "<settings><servers><server><id>corp</id><username>u</username><password>p</password></server></servers>
         <profiles><profile><id>x</id><repositories><repository><id>corp</id><url>https://repo.example/releases</url>
         </repository></repositories></profile></profiles></settings>",
    );
    let settings = Settings::load(&file).unwrap();
    assert_eq!(
        settings
            .credentials(None, "https://repo.example/other/")
            .len(),
        1
    );
    // A project naming the server id does not get its password.
    assert!(
        settings
            .credentials(Some("corp"), "https://evil.example/")
            .is_empty()
    );
    assert!(
        settings
            .credentials(Some("corp"), "http://repo.example/")
            .is_empty()
    );
}

#[test]
fn rewrites_only_what_it_read() {
    let site = |start, end, text: &str| Site::new(PathBuf::from("f"), start..end, text);
    let (a, b) = (site(2, 5, "1.0"), site(9, 10, "2"));
    let out = apply::rewrite(b"a=1.0\r\nb=2\r\n", vec![(&b, "30"), (&a, "1.0.1")]).unwrap();
    assert_eq!(out, b"a=1.0.1\r\nb=30\r\n");
    assert!(apply::rewrite(b"a=1.1\r\nb=2\r\n", vec![(&a, "9")]).is_err());
}

fn metadata(versions: &[&str]) -> ResponseTemplate {
    let list: String = versions
        .iter()
        .map(|v| format!("<version>{v}</version>"))
        .collect();
    ResponseTemplate::new(200).set_body_string(format!(
        "<?xml version=\"1.0\"?><metadata><versioning><versions>{list}</versions></versioning></metadata>"
    ))
}

fn run_plan(dir: &Path, settings: Settings, options: Options) -> Plan {
    let found = scan::scan(dir).unwrap();
    // The blocking client must not run on the async test runtime.
    let base = dir.to_path_buf();
    std::thread::spawn(move || plan::plan(&found, &base, &settings, &options, &|_, _| {}).unwrap())
        .join()
        .unwrap()
}

#[test(flavor = "multi_thread", worker_threads = 2)]
async fn plans_and_applies_against_an_authenticated_repository() {
    let server = MockServer::start().await;
    for (artifact, versions) in [
        ("core", &["1.0", "1.1", "1.2", "2.0"][..]),
        // Lags behind: the shared property can only go as far as this one.
        ("extra", &["1.0", "1.1"][..]),
        ("own", &["3.0", "3.1-SNAPSHOT", "3.1-rc1"][..]),
    ] {
        Mock::given(path(format!("/m2/x/{artifact}/maven-metadata.xml")))
            .and(basic_auth("u", "p"))
            .respond_with(metadata(versions))
            .mount(&server)
            .await;
    }
    let dir = Dir::new();
    let pom = format!(
        "<project><artifactId>a</artifactId><properties><v>1.0</v></properties>
         <repositories><repository><id>corp</id><url>{}/m2</url></repository></repositories><dependencies>
         <dependency><groupId>x</groupId><artifactId>core</artifactId><version>${{v}}</version></dependency>
         <dependency><groupId>x</groupId><artifactId>extra</artifactId><version>${{v}}</version></dependency>
         <dependency><groupId>x</groupId><artifactId>own</artifactId><version>3.0</version></dependency>
         <dependency><groupId>x</groupId><artifactId>gone</artifactId><version>1.0</version></dependency>
         </dependencies></project>",
        server.uri()
    );
    dir.write("pom.xml", &pom);
    let options = Options {
        public: false,
        ..Options::default()
    };

    // Without the user's say-so the project's repository gets no password, so nothing can be read.
    let mut anonymous = Settings::default();
    anonymous.warnings.clear();
    let denied = run_plan(&dir.0, anonymous, options.clone());
    assert!(denied.updates.is_empty());

    let settings_file = dir.write(
        "settings.xml",
        &format!(
            "<settings><servers><server><id>corp</id><username>u</username><password>p</password></server></servers>
             <mirrors><mirror><id>corp</id><mirrorOf>nothing</mirrorOf><url>{}/m2</url></mirror></mirrors></settings>",
            server.uri()
        ),
    );
    let plan = run_plan(&dir.0, Settings::load(&settings_file).unwrap(), options);
    assert_eq!(plan.updates.len(), 1, "{plan:?}");
    assert_eq!(plan.updates[0].target.as_deref(), Some("1.1"));
    assert!(
        plan.updates[0].notes[0].contains("x:core has 2.0"),
        "{:?}",
        plan.updates[0].notes
    );
    assert_eq!(plan.current, 1);
    assert!(
        plan.skipped.iter().any(|s| s.name == "x:gone"),
        "{:?}",
        plan.skipped
    );

    let update = &plan.updates[0];
    apply::apply(&[(update.site.clone(), update.target.clone().unwrap())]).unwrap();
    assert_eq!(dir.read("pom.xml"), pom.replace("<v>1.0</v>", "<v>1.1</v>"));
}

#[test]
fn finds_the_projects_below_a_directory() {
    let dir = Dir::new();
    for file in [
        "maven/pom.xml",
        "maven/module/pom.xml",
        "group/gradle/settings.gradle.kts",
        "group/gradle/app/build.gradle.kts",
        "group/catalog/gradle/libs.versions.toml",
        "group/extensions/.mvn/extensions.xml",
        "scripts/shared.gradle",
        "scripts/nested/pom.xml",
        "src/kept/pom.xml",
        "target/ignored/pom.xml",
        ".hidden/pom.xml",
        "other/gradle.properties",
    ] {
        dir.write(file, "");
    }
    let mut warnings = Vec::new();
    let found: Vec<String> = projects::discover(&dir.0, true, &mut warnings)
        .iter()
        .map(|p| p.strip_prefix(&dir.0).unwrap().display().to_string())
        .collect();
    assert_eq!(
        found,
        [
            "group/catalog",
            "group/extensions",
            "group/gradle",
            "maven",
            "scripts/nested",
            "scripts/shared.gradle",
            "src/kept",
        ]
    );
    assert!(warnings.is_empty(), "{warnings:?}");
}

#[test(flavor = "multi_thread", worker_threads = 2)]
async fn reports_on_each_project_in_every_format() {
    let server = MockServer::start().await;
    Mock::given(path("/x/shared/maven-metadata.xml"))
        .respond_with(metadata(&["1.0", "1.1", "2.0"]))
        // Both projects use it; one lookup serves them.
        .expect(1)
        .mount(&server)
        .await;
    let dir = Dir::new();
    let pom = |extra: &str| {
        format!(
            "<project><artifactId>a</artifactId><repositories><repository><url>{}</url></repository>
             </repositories><dependencies>
             <dependency><groupId>x</groupId><artifactId>shared</artifactId><version>1.0</version></dependency>
             {extra}</dependencies></project>",
            server.uri()
        )
    };
    dir.write("one/pom.xml", &pom(""));
    dir.write(
        "t<w>o, \"q\"/pom.xml",
        &pom("<dependency><groupId>x</groupId><artifactId>=odd</artifactId><version>${no}</version></dependency>"),
    );
    dir.write("broken/pom.xml", "<project>");

    let root = dir.0.clone();
    let findings = std::thread::spawn(move || {
        let options = Options {
            public: false,
            ..Options::default()
        };
        projects::check(&root, &Settings::default(), &options, &|_, _, _| {}).unwrap()
    })
    .join()
    .unwrap();

    let names: Vec<&str> = findings.projects.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, ["broken", "one", "t<w>o, \"q\""]);
    let total = Totals::all(&findings);
    assert_eq!((total.ready, total.skipped, total.warnings), (2, 1, 1));

    let text = export::render(&findings, Format::Text);
    assert!(text.contains("3 project(s): 2 to update"), "{text}");
    assert!(text.contains("=== one ===\n\npom.xml\n"), "{text}");

    let json = export::render(&findings, Format::Json);
    let json: quench_serde::Value = quench_serde::json::from_str(&json).unwrap();
    assert_eq!(json["summary"]["toUpdate"].as_i64(), Some(2));
    assert_eq!(json["projects"][1]["project"].as_str(), Some("one"));
    assert_eq!(
        json["projects"][1]["updates"][0]["target"].as_str(),
        Some("1.1")
    );

    let csv = export::render(&findings, Format::Csv);
    assert!(
        csv.contains("\r\none,pom.xml,update,x:shared,,1.0,1.1,minor,2.0,\r\n"),
        "{csv}"
    );
    assert!(
        csv.contains("\r\n\"t<w>o, \"\"q\"\"\",pom.xml,skipped,x:=odd,"),
        "{csv}"
    );

    let html = export::render(&findings, Format::Html);
    assert!(html.contains("t&lt;w&gt;o, &quot;q&quot;"), "{html}");
    assert!(!html.contains("t<w>o"), "{html}");

    assert_eq!(Format::from_path(Path::new("a/b.HTM")), Ok(Format::Html));
    assert!(Format::from_path(Path::new("report.xml")).is_err());
}

/// `name tag file` for every image, with the fixed parts of a composed tag around a `|`.
fn images(scan: &Scan, base: &Path) -> BTreeSet<String> {
    scan.usages
        .iter()
        .filter_map(|u| {
            let image = u.image.as_ref()?;
            let tag = if image.prefix.is_empty() && image.suffix.is_empty() {
                u.site.text.clone()
            } else {
                format!("{}|{}|{}", image.prefix, u.site.text, image.suffix)
            };
            let file = u.site.file.strip_prefix(base).unwrap().display();
            Some(format!("{} {tag} {file}", u.group))
        })
        .collect()
}

#[test]
fn orders_docker_tags_within_their_kind() {
    let up = |a, b| tag::is_upgrade(a, b, false);
    assert!(up("12.13-alpine", "12.22-alpine"));
    assert!(up("12.13-alpine", "17.2-alpine"));
    assert!(!up("12.13-alpine", "12.22"), "another variant");
    assert!(!up("12.13-alpine", "13-alpine"), "another precision");
    assert!(!up("3.18", "3.21.3"), "another precision");
    assert!(!up("3.18", "20240101"), "a date");
    assert!(!up("3.9-alpine3.18", "3.10-alpine3.19"));
    assert!(up("4.5.5-1", "4.5.5-2"));
    assert!(up("17.0.9_9-jdk-jammy", "17.0.10_7-jdk-jammy"));
    assert!(!up("17.0.9_9-jdk-jammy", "17.0.10_7-jre-jammy"));
    assert!(up("8u212-b05-jdk", "8u402-b06-jdk"));
    assert!(up("v1.2.0", "v1.3.0"));
    assert!(!up("v1.2.0", "1.3.0"));
    assert!(!up("1.0", "1.1-rc1"));
    assert!(tag::is_upgrade("1.0", "1.1-rc1", true));
    assert!(up("2.0.0-rc1", "2.0.0"));
    assert!(!up("2.0.0-rc1", "2.1.0-rc1"));
    assert!(!up("1.0", "latest"));
    for floating in ["latest", "alpine", "lts", "jdk17"] {
        assert!(tag::unusable(floating).is_some(), "{floating}");
    }
    assert_eq!(version::level("v1.2.0", "v1.3.0"), Level::Minor);
}

#[test]
fn names_the_registry_of_an_image() {
    let at = |name| {
        let (host, path) = docker::locate(name);
        format!("{host} {path}")
    };
    assert!(!docker::is_name("registry.example.io"));
    assert!(docker::is_name("registry.example.io/app"));
    assert_eq!(at("alpine"), "docker.io library/alpine");
    assert_eq!(at("grafana/grafana"), "docker.io grafana/grafana");
    assert_eq!(at("index.docker.io/redis"), "docker.io library/redis");
    assert_eq!(at("quay.io/a/b"), "quay.io a/b");
    assert_eq!(at("localhost:5000/a"), "localhost:5000 a");
    let reference = docker::split("host:5000/a:${TAG:-1.0}");
    assert_eq!(reference.name, "host:5000/a");
    assert_eq!(reference.tag.map(|t| t.1), Some("${TAG:-1.0}"));
}

#[test]
fn reads_images_wherever_they_are_named() {
    let dir = Dir::new();
    dir.write(
        "Dockerfile",
        "# FROM commented:1\n\
         ARG VERSION=3.18\n\
         ARG BASE=\"debian:12.1\"\n\
         ARG REGISTRY=reg.example\n\
         ARG NOTHING\n\
         FROM --platform=linux/amd64 alpine:${VERSION} AS build\n\
         RUN echo \\\n\
         FROM nothing:1\n\
         FROM $BASE\n\
         FROM ${REGISTRY}/tool:1.0-slim\n\
         FROM node:${VERSION}-alpine\n\
         FROM build\n\
         FROM alpine\n\
         FROM x:${NOTHING}\n\
         FROM y:1.0@sha256:abc\n\
         COPY --from=build /a /b\n\
         COPY --from=nginx:1.25 /c /d\n\
         FROM scratch\n",
    );
    dir.write(
        "deploy/docker-compose.yml",
        "services:\n  db:\n    image: postgres:10.23-alpine # old\n  cache:\n    image: \"redis:${REDIS:-8.2.3}\"\n  \
         web:\n    image: nginx:latest\n  own:\n    image: ${OWN}\n",
    );
    dir.write(
        "helm/values.yaml",
        "web:\n  image:\n    repository: reg.example/infra/nginx\n    pullPolicy: Always\n    tag: \"1.20.1\"\n\
         list:\n  - registry: quay.io\n    repository: a/b\n    tag: v1.0.0\n  - repository: reg.example/c/\n    \
         appName: scim\n    tag: 4.5.5-1\n  - repository: reg.example/d\n    tag: <<TAG>>\n\
         script: |\n  image: not:1.0\nspec:\n  containers:\n    - name: x\n      image: busybox:1.36\n    \
         - image: '{{ .Values.image }}'\n",
    );
    dir.write(
        "src/test/resources/testcontainers.properties",
        "ryuk.container.image=reg.example/testcontainers/ryuk:0.7.0\n",
    );
    dir.write(
        "src/test/java/T.java",
        r#"import org.testcontainers.containers.GenericContainer;
        class T {
            // new GenericContainer<>("commented:1.0");
            static final String REDIS_IMAGE = "redis:7.0";
            static final String HOST = "localhost:8080";
            Object a = DockerImageName
                    .parse("reg.example/postgres:12.13-alpine")
                    .asCompatibleSubstituteFor("postgres");
            Object b = new GenericContainer<>("mariadb:11.1");
            Object c = new MariaDBContainer<>("mariadb:11.2");
            Object d = parse("not:1.0");
        }"#,
    );
    dir.write(
        "src/main/java/Other.java",
        "class Other { String image = \"ignored:1.0\"; }",
    );
    dir.write(
        "pom.xml",
        "<project><artifactId>a</artifactId><properties><base>eclipse-temurin:17.0.1</base><jre>21.0.1</jre></properties>
         <build><plugins>
           <plugin><artifactId>docker-maven-plugin</artifactId><configuration><images><image><name>own:1</name>
             <build><from>${base}</from></build></image></images></configuration></plugin>
           <plugin><artifactId>jib-maven-plugin</artifactId><configuration><from><image>amazoncorretto:${jre}</image></from>
             </configuration></plugin>
           <plugin><artifactId>mail-plugin</artifactId><configuration><from>me:1.0</from></configuration></plugin>
         </plugins></build></project>",
    );
    let scan = scan::scan(&dir.0).unwrap();
    let java = "src/test/java/T.java";
    let values = "helm/values.yaml";
    assert_eq!(
        images(&scan, &dir.0),
        set(&[
            "alpine 3.18 Dockerfile",
            "debian 12.1 Dockerfile",
            "reg.example/tool 1.0-slim Dockerfile",
            "node |3.18|-alpine Dockerfile",
            "nginx 1.25 Dockerfile",
            "postgres 10.23-alpine deploy/docker-compose.yml",
            "redis 8.2.3 deploy/docker-compose.yml",
            &format!("reg.example/infra/nginx 1.20.1 {values}"),
            &format!("quay.io/a/b v1.0.0 {values}"),
            &format!("reg.example/c/scim 4.5.5-1 {values}"),
            &format!("busybox 1.36 {values}"),
            // `latest` is read, and left alone when the plan is made.
            "nginx latest deploy/docker-compose.yml",
            "reg.example/testcontainers/ryuk 0.7.0 src/test/resources/testcontainers.properties",
            &format!("redis 7.0 {java}"),
            &format!("reg.example/postgres 12.13-alpine {java}"),
            &format!("mariadb 11.1 {java}"),
            &format!("mariadb 11.2 {java}"),
            "eclipse-temurin 17.0.1 pom.xml",
            "amazoncorretto 21.0.1 pom.xml",
        ])
    );
    for usage in &scan.usages {
        let bytes = std::fs::read(&usage.site.file).unwrap();
        assert_eq!(
            &bytes[usage.site.start..usage.site.end],
            usage.site.text.as_bytes(),
            "{usage:?}"
        );
    }
    let skipped: BTreeSet<&str> = scan.skipped.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(
        skipped,
        BTreeSet::from([
            "image alpine",
            "image x:${NOTHING}",
            "image y:1.0@sha256:abc",
            "image ${OWN}",
            "image reg.example/d:<<TAG>>",
        ])
    );
    assert!(scan.warnings.is_empty(), "{:?}", scan.warnings);
    assert!(
        scan::scan_with(&dir.0, false)
            .unwrap()
            .usages
            .iter()
            .all(|u| u.image.is_none())
    );
}

#[test]
fn applies_renovate_rules_to_images() {
    let dir = Dir::new();
    let file = dir.write(
        "renovate.json",
        r#"{"packageRules": [
            {"matchDatasources": ["docker"], "matchPackageNames": ["postgres"], "allowedVersions": "<=16"},
            {"matchDatasources": ["maven"], "enabled": false},
            {"matchManagers": ["dockerfile"], "matchPackageNames": ["redis"], "enabled": false}
        ]}"#,
    );
    let mut warnings = BTreeSet::new();
    let config = Config::load(&file, &dir.0, None, &mut warnings);
    let site = Site::new(dir.0.join("Dockerfile"), 0..1, "1");
    let postgres = docker::usage("postgres", site.clone(), ("", ""), "dockerfile");
    assert!(config.allows(&postgres, "16-alpine", Level::Major));
    assert!(!config.allows(&postgres, "17-alpine", Level::Major));
    let redis = docker::usage("redis", site.clone(), ("", ""), "dockerfile");
    assert!(!config.allows(&redis, "8.0", Level::Major));
    let composed = docker::usage("redis", site, ("", ""), "docker-compose");
    assert!(config.allows(&composed, "8.0", Level::Major));
    assert!(!config.allows(&usage("g", "a", &dir.0), "2", Level::Major));
    assert!(warnings.is_empty(), "{warnings:?}");
}

#[test(flavor = "multi_thread", worker_threads = 2)]
async fn updates_images_from_a_registry_that_wants_a_token() {
    let server = MockServer::start().await;
    let challenge = format!(
        "Bearer realm=\"{}/token\",service=\"registry\"",
        server.uri()
    );
    // The token service knows the login `u:p`.
    Mock::given(path("/token"))
        .and(basic_auth("u", "p"))
        .and(query_param("scope", "repository:team/db:pull"))
        .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"token":"t0k"}"#))
        .mount(&server)
        .await;
    Mock::given(path("/v2/team/db/tags/list"))
        .and(header("authorization", "Bearer t0k"))
        .and(query_param("last", "b"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(r#"{"tags":["12.22-alpine","13.1-alpine","latest"]}"#),
        )
        .mount(&server)
        .await;
    // The first page points on to the second.
    Mock::given(path("/v2/team/db/tags/list"))
        .and(header("authorization", "Bearer t0k"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("link", "</v2/team/db/tags/list?last=b>; rel=\"next\"")
                .set_body_string(r#"{"tags":["12.13-alpine","12.14","12.20-alpine"]}"#),
        )
        .mount(&server)
        .await;
    Mock::given(path("/v2/team/db/tags/list"))
        .respond_with(ResponseTemplate::new(401).insert_header("www-authenticate", &challenge))
        .mount(&server)
        .await;
    let dir = Dir::new();
    let host = server.uri().replace("http://", "");
    let compose = format!("services:\n  db:\n    image: {host}/team/db:12.13-alpine\n");
    dir.write("compose.yaml", &compose);

    // Not signed in: nothing can be read, and the way to sign in is named.
    let denied = run_plan(&dir.0, Settings::default(), Options::default());
    assert!(denied.updates.is_empty(), "{denied:?}");
    assert!(
        denied.warnings.iter().any(|w| w.contains("docker login")),
        "{:?}",
        denied.warnings
    );

    // dTpw is `u:p`.
    let config = dir.write(
        "config.json",
        &format!(r#"{{"auths": {{"{host}": {{"auth": "dTpw"}}}}}}"#),
    );
    let mut settings = Settings::default();
    settings.docker = Auth::load(&config).unwrap();
    let plan = run_plan(&dir.0, settings, Options::default());
    assert_eq!(plan.updates.len(), 1, "{plan:?}");
    let update = &plan.updates[0];
    assert_eq!(update.target.as_deref(), Some("12.22-alpine"));
    assert_eq!(update.beyond.as_deref(), Some("13.1-alpine"));
    apply::apply(&[(update.site.clone(), update.target.clone().unwrap())]).unwrap();
    assert_eq!(
        dir.read("compose.yaml"),
        compose.replace("12.13-alpine", "12.22-alpine")
    );
}

#[test(flavor = "multi_thread", worker_threads = 2)]
async fn one_refused_image_does_not_cost_the_rest_of_its_registry() {
    let server = MockServer::start().await;
    Mock::given(path("/v2/z/tags/list"))
        .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"tags":["1.0","1.1"]}"#))
        .mount(&server)
        .await;
    Mock::given(path_regex("/v2/.*"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&server)
        .await;
    let dir = Dir::new();
    let host = server.uri().replace("http://", "");
    let file: String = ["a", "b", "c", "d", "z"]
        .iter()
        .map(|n| format!("FROM {host}/{n}:1.0\n"))
        .collect();
    dir.write("Dockerfile", &file);
    // One at a time, so that every refusal comes before the image that is there.
    let options = Options {
        jobs: 1,
        ..Options::default()
    };
    let plan = run_plan(&dir.0, Settings::default(), options);
    assert_eq!(plan.updates.len(), 1, "{plan:?}");
    assert_eq!(plan.skipped.len(), 4, "{plan:?}");
}

#[test]
fn keeps_private_images_off_public_registries() {
    let dir = Dir::new();
    dir.write("Dockerfile", "FROM team/app:1.0\n");
    let options = Options {
        private: vec!["team".to_string()],
        ..Options::default()
    };
    // Nothing is asked, so this needs no network.
    let plan = run_plan(&dir.0, Settings::default(), options);
    assert!(
        plan.skipped[0].reason.contains("private"),
        "{:?}",
        plan.skipped
    );
}

#[test]
fn counts_repositories_without_a_build_as_projects() {
    let dir = Dir::new();
    dir.write("charts/.git/HEAD", "");
    dir.write("charts/web/values.yaml", "");
    dir.write("code/.git/HEAD", "");
    dir.write("code/Dockerfile", "");
    dir.write("code/service/pom.xml", "");
    dir.write("loose/Dockerfile", "");
    let found = |docker| -> Vec<String> {
        projects::discover(&dir.0, docker, &mut Vec::new())
            .iter()
            .map(|p| p.strip_prefix(&dir.0).unwrap().display().to_string())
            .collect()
    };
    assert_eq!(
        found(true),
        [
            "charts",
            "code/Dockerfile",
            "code/service",
            "loose/Dockerfile"
        ]
    );
    assert_eq!(found(false), ["code/service"]);
}

quench_test::main!();

# ratchet

`cargo upgrade` for Maven and Gradle, and the Docker images those projects use. It reads their files, asks the Maven
repositories and image registries what has been released, and writes the new versions back. It runs on your machine: no
bot, no service, and no Maven, Gradle or Docker run. Only the version text changes, so formatting, comments and line
endings stay as they were.

```sh
cargo install --path .

ratchet check                      # what can be updated here (changes nothing)
ratchet upgrade --dry-run          # the same, as `upgrade` would see it
ratchet upgrade                    # apply minor and patch updates
ratchet upgrade --major            # apply major ones too
ratchet upgrade --patch            # patch only
ratchet upgrade -i                 # ask about each one
ratchet upgrade -p 'org.springframework*' -p jackson.version
ratchet upgrade -x com.google.guava
ratchet upgrade -p postgres        # an image by the last part of its name, or in full
ratchet check --no-docker          # build files only
ratchet check -v ~/code/project    # also show skipped declarations and why
ratchet report ~/code -o deps.html # check every project there and write the findings to a file
```

`PATH` can be a project, a directory of projects, or one build file. `update` is an alias of `upgrade`. There is no
undo: run it on a clean git tree, then review `git diff` and build.

## Reports on many projects

`ratchet report [PATH]` searches `PATH` recursively, checks each project on its own and writes one document. The
extension of the `-o` file chooses the format; repeat `-o` to get several from one run.

```sh
ratchet report ~/code -o deps.html -o deps.csv -o deps.json -o deps.txt
```

| File    | Contents |
| ------- | -------- |
| `.txt`  | totals, then each project as `check -v` prints it |
| `.json` | `root`, `summary`, `warnings` and, per project, what `check --json` prints |
| `.csv`  | one row per finding; `status` is `update`, `beyond-limit`, `held`, `skipped` or `warning`. A project with none of these has no row. |
| `.html` | a single self-contained page: a summary table linking to a section per project |

A project is the outermost directory holding a `pom.xml`, a Gradle build or settings script, a version catalog (also
in `gradle/`) or `.mvn/extensions.xml`; everything below it belongs to it. A git repository with no build below it,
such as one of Helm charts, is checked as a whole for its images. Other `*.gradle` files, Dockerfiles and Compose files
outside any project are listed one by one. Hidden and build output directories are not searched. `report` takes the same selection and
repository options as `check`. A library used by several projects is looked up once.

Because projects are checked separately, a Maven parent kept in a *sibling* project is treated like any released
parent: it is looked up in the repositories, and properties defined only there are not found. `ratchet check PATH`
reads the whole tree as one and does resolve them.

## What it reads

| Build  | Declarations |
| ------ | ------------ |
| Maven  | parents, dependencies, `dependencyManagement` and imported BOMs, plugins, extensions (also `.mvn/extensions.xml`), annotation processor paths, profiles. Versions may be literals or properties, defined in the same POM or a parent in the tree. |
| Gradle | version catalogs (`*.versions.toml`), `"group:artifact:version"` and `group:`/`name:`/`version:` declarations, `plugins { id(..) version .. }`, and variables from `gradle.properties`, `ext`, `extra` or `buildSrc` / `build-logic` constants. Groovy and Kotlin scripts. |

Libraries that share a property or `version.ref` move together, to the newest version **all** of them have.

## Docker images

| File | References |
| ---- | ---------- |
| `Dockerfile`, `Dockerfile.*`, `*.Dockerfile`, `Containerfile` | `FROM` and `COPY --from`, including tags and names taken from `ARG` defaults |
| any `*.yml` / `*.yaml` | `image:` (Compose, Kubernetes, CI), `${TAG:-1.2}` defaults, and Helm's `repository:` + `tag:` (with `registry:` or `appName:`) |
| `testcontainers.properties` | `*.image=` |
| Java, Kotlin, Groovy sources that use Testcontainers | `DockerImageName.parse("..")`, `..Container("..")`, constants named `..image..` |
| POMs | `<from>` of the fabric8 / JKube plugins and Jib's `<from><image>`, through properties |

Tags are not versions by any standard, so the choice is cautious. A tag moves only to one of the same shape:

- the same variant: `12.13-alpine` to `12.22-alpine`, never to `12.22`;
- the same precision: `3.18` to `3.20`, not to `3.20.1`;
- build numbers count: `4.5.5-1` to `4.5.5-2`, `17.0.9_9-jdk` to `17.0.10_7-jdk`.

Skipped, with the reason shown by `-v`: untagged and floating tags (`latest`, `lts`, `alpine`), snapshots, digest pins,
and tags filled in from variables or placeholders.

### Registries

Each image is asked of its own registry (Docker Hub when the name has none). Logins are those `docker login` stored in
`$DOCKER_CONFIG/config.json` or `~/.docker/config.json` (`--docker-config FILE`); credential helpers are not
supported. A login is used only for its own registry.

A name without a registry **is looked up on Docker Hub**, even if your cluster adds a private registry when it deploys.
Then your internal name leaves the machine, and a stranger's image of that name could supply the "update". Name such
prefixes in `--private` / `RATCHET_PRIVATE` (`team` covers `team/app`). `--no-public` skips all public registries.

## Which versions are chosen

- Ordering is Maven's (`ComparableVersion`).
- By default the major number stays; the newer major is listed beside it. `--major` applies it.
- Pre-releases are ignored unless `--pre`, or the current version is a pre-release of the same release
  (`1.4.0-alpha07` may become `1.4.0-rc01`). Snapshots are never chosen or replaced.
- The variant stays: `-jre` does not become `-android`, `-groovy-4.0` does not become `-groovy-5.0`.

## Repositories and credentials

Asked, and their answers combined:

1. repositories named in the project's POMs or Gradle scripts,
2. repositories of the active profiles in `~/.m2/settings.xml` (`--settings FILE`, `--no-settings`; mirrors apply to
   Maven builds),
3. `--repo URL` or `--repo SERVER_ID=URL`,
4. Maven Central, plus Google and the Gradle plugin portal for Gradle builds (`--no-public` turns these off).

**Internal libraries.** By default every library name is also looked up in the public repositories. To keep internal
names away from them, name the groups (a group covers those below it):

```sh
export RATCHET_PRIVATE=com.example,org.acme      # or --private com.example
```

**Passwords** come from `<server>` entries in `settings.xml`. One is sent only to an address that your own
configuration (a settings repository or mirror, or `--repo`) ties to that server; the login is then used for any
repository on that host, which covers Gradle builds on the same Artifactory. A project file cannot redirect it by
naming the server id. Encrypted Maven passwords are not supported.

## Renovate configuration

`renovate.json5` / `renovate.json` / `.renovaterc` files are honoured (`--no-renovate` ignores them):
`enabled`, `ignoreDeps`, `ignorePaths`, `includePaths`, and `packageRules` with `enabled` or `allowedVersions`,
matched by `matchPackageNames`, `matchDepNames`, `matchPackagePrefixes`, `matchPackagePatterns`, `matchUpdateTypes`,
`matchManagers`, `matchDatasources` (images are the `docker` datasource, named as written without the tag). A rule using another matcher is ignored with a warning. Grouping, schedules and
built-in presets do not apply here.

Shared presets (`local>team/renovate-bot:default.json5`) are read from a checkout:

```sh
ratchet check --preset-dir ~/code/renovate-bot
```

## Scripting

`--json` prints the plan. `check --exit-code` exits with status 2 when there is something to update.

## Limits

- Nothing is executed, so versions computed by build logic are not found, and some are reported as skipped.
- A property that only overrides a version managed by an external parent POM (say `tomcat.version` under
  `spring-boot-starter-parent`), and is not referenced in the tree, is not detected.
- Version ranges, dynamic versions (`1.+`) and composed ones (`${a}-x`) are left alone.
- Gradle and Maven wrappers and other dependencies (npm, Helm charts, Terraform) are not touched.
- Image digests are not updated. Images inside YAML text blocks (embedded manifests, chart annotations), in one-line
  `{ image: .. }` mappings, in Jenkinsfiles and in Gradle's `jib` block are not read.
- HTTP proxies are not supported.

## Development

```sh
cargo test
cargo clippy --all-targets -- -D warnings
```

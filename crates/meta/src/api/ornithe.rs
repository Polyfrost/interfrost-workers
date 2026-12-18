use crate::api::minecraft::{DISABLE_BASE64_INTRINSICS, disable_base64_intrinsics};
use crate::utils::prelude::*;
use interfrost::api::minecraft::{
	Argument, ArgumentType, ArgumentValue, JavaVersion, Library, Os, OsRule, Rule, RuleAction,
};
use interfrost::api::modded::{LoaderVersion, Manifest, PartialVersionInfo, Version};

const META_URL: &str = "https://meta.ornithemc.net/v3/versions";
const MC_VERSIONS_URL: &str = "https://ornithemc.net/mc-versions";
const MAVEN_URL: &str = "https://maven.ornithemc.net/releases/";
const LEGACY_FABRIC_MAVEN: &str = "https://maven.legacyfabric.net/";
const LWJGL_METADATA_URL: &str =
	"https://maven.legacyfabric.net/org/lwjgl/lwjgl/lwjgl/maven-metadata.xml";
const GENERATION: u8 = 2;
const TEMPLATE_GAME_VERSION: &str = "1.8.9";
const INTERMEDIARY_GROUP: &str = "net.ornithemc:calamus-intermediary";
const BATCH_SIZE: usize = 100;
const FIRST_THREAD: &str = "-XstartOnFirstThread";
const JAVA_OVERRIDES: &[(&str, u32, &str)] = &[("1.8.9", 25, "java-runtime-epsilon")];

fn escape(game_version: &str) -> String {
	game_version.replace(' ', "%20")
}

#[tracing::instrument(skip(semaphore, upload_files, mirror_artifacts))]
pub async fn fetch(
	semaphore: Arc<Semaphore>,
	upload_files: &crate::UploadFiles,
	mirror_artifacts: &crate::MirrorArtifacts,
) -> crate::utils::Result<()> {
	let format_version = interfrost::api::modded::CURRENT_ORNITHE_FORMAT_VERSION;
	tracing::info!("fetching ornithe (gen{GENERATION}) mod loader metadata!");

	let manifest_path = format!("ornithe/v{format_version}/manifest.json");
	let libraries_path = format!("ornithe/v{format_version}/game-libraries.json");

	let existing_manifest =
		crate::utils::fetch_json::<Manifest>(&crate::utils::format_url(&manifest_path), &semaphore)
			.await
			.ok();
	let loaders = crate::utils::fetch_json::<Vec<OrnitheVersion>>(
		&format!("{META_URL}/gen{GENERATION}/fabric-loader"),
		&semaphore,
	)
	.await?;
	let intermediaries = crate::utils::fetch_json::<Vec<OrnitheVersion>>(
		&format!("{META_URL}/gen{GENERATION}/intermediary"),
		&semaphore,
	)
	.await?;

	let mut game_libraries = crate::utils::fetch_json::<HashMap<String, Vec<Library>>>(
		&crate::utils::format_url(&libraries_path),
		&semaphore,
	)
	.await
	.unwrap_or_default();
	// Legacy Fabric being down only delays LWJGL upgrades; the rest of Ornithe still updates
	let lwjgl = match crate::utils::fetch_xml::<XmlMetadata>(LWJGL_METADATA_URL, &semaphore).await {
		Ok(metadata) => Some(metadata.versioning.release),
		Err(err) => {
			tracing::warn!("failed to fetch legacy fabric lwjgl metadata: {err:?}");
			None
		}
	};
	let libraries_changed = template_libraries_changed(&game_libraries, &semaphore).await?
		|| game_libraries
			.values()
			.flatten()
			.any(crate::utils::is_unpinned);
	let hashes = crate::utils::LibraryHashes::new();

	let natives_changed = add_windows_arm64(&mut game_libraries);

	let (new_loaders, mut new_games) =
		changed_versions(existing_manifest.as_ref(), &loaders, &intermediaries);

	let stale_arguments = match loaders.first() {
		Some(loader) => crate::utils::fetch_json::<PartialVersionInfo>(
			&crate::utils::format_url(&format!(
				"ornithe/v{format_version}/versions/{TEMPLATE_GAME_VERSION}/{}.json",
				loader.version
			)),
			&semaphore,
		)
		.await
		.is_ok_and(|profile| {
			profile.libraries.iter().any(|library| {
				!library.name.starts_with(INTERMEDIARY_GROUP) && crate::utils::is_unpinned(library)
			}) || !starts_on_first_thread(&profile, &Os::OsxArm64)
				|| disables_base64_intrinsics(profile.arguments.as_ref())
					!= disables_base64_intrinsics(Some(&retarget_arguments(
						None,
						TEMPLATE_GAME_VERSION,
					)))
		}),
		None => false,
	};

	if stale_arguments
		|| libraries_changed
		|| natives_changed
		|| game_libraries.values().flatten().any(|library| {
			lwjgl
				.as_deref()
				.is_some_and(|latest| legacy_fabric_lwjgl(library).is_some_and(|x| x != latest))
				|| unmirrored_downloads(library)
		}) {
		new_games = intermediaries.iter().collect();
	}

	if new_loaders.is_empty() && new_games.is_empty() {
		tracing::info!("ornithe metadata is already up to date!");
		return Ok(());
	}

	let required_games = if new_loaders.is_empty() {
		new_games.clone()
	} else {
		intermediaries.iter().collect()
	};
	let missing_games = required_games
		.iter()
		.filter(|game| libraries_changed || !game_libraries.contains_key(&game.version))
		.collect::<Vec<_>>();

	for batch in missing_games.chunks(BATCH_SIZE) {
		let fetched = futures::future::try_join_all(
			batch
				.iter()
				.map(|game| fetch_game_libraries(game, &semaphore, &hashes, mirror_artifacts)),
		)
		.await?;

		for (game, libraries) in batch.iter().zip(fetched) {
			game_libraries.insert(game.version.clone(), libraries);
		}
	}

	add_windows_arm64(&mut game_libraries);

	if let Some(lwjgl) = &lwjgl {
		upgrade_lwjgl(&mut game_libraries, lwjgl, &semaphore).await?;
	}

	for library in game_libraries.values_mut().flatten() {
		mirror_downloads(library, mirror_artifacts)?;
	}

	let required_loaders = if new_games.is_empty() {
		new_loaders.clone()
	} else {
		loaders.iter().collect()
	};
	let mut base_profiles = HashMap::new();

	for batch in required_loaders.chunks(BATCH_SIZE) {
		let fetched = futures::future::try_join_all(batch.iter().map(|loader| {
			let url = format!(
				"{META_URL}/gen{GENERATION}/fabric-loader/{TEMPLATE_GAME_VERSION}/{}/profile/json",
				loader.version
			);
			let semaphore = semaphore.clone();

			async move { crate::utils::fetch_json::<PartialVersionInfo>(&url, &semaphore).await }
		}))
		.await?;

		for (loader, mut profile) in batch.iter().zip(fetched) {
			profile
				.libraries
				.retain(|library| !library.name.starts_with(INTERMEDIARY_GROUP));

			for library in &mut profile.libraries {
				crate::utils::pin_library(
					library,
					MAVEN_URL,
					&hashes,
					&semaphore,
					mirror_artifacts,
				)
				.await?;
			}

			base_profiles.insert(loader.version.clone(), profile);
		}
	}

	for game in &intermediaries {
		let loaders = if new_games.iter().any(|x| x.version == game.version) {
			loaders.iter().collect::<Vec<_>>()
		} else {
			new_loaders.clone()
		};

		let Some(libraries) = game_libraries.get(&game.version) else {
			continue;
		};

		for loader in loaders {
			let Some(base) = base_profiles.get(&loader.version) else {
				continue;
			};

			let profile = build_profile(base, game, libraries);
			let version_path = format!(
				"ornithe/v{format_version}/versions/{}/{}.json",
				game.version, loader.version
			);

			upload_files.insert(
				version_path,
				crate::utils::UploadFile {
					file: Bytes::from(serde_json::to_vec(&profile)?),
					content_type: Some("application/json".to_string()),
				},
			);
		}
	}

	upload_files.insert(
		libraries_path,
		crate::utils::UploadFile {
			file: Bytes::from(serde_json::to_vec(&game_libraries)?),
			content_type: Some("application/json".to_string()),
		},
	);

	let manifest = Manifest {
		game_versions: intermediaries
			.into_iter()
			.map(|game| Version {
				id: game.version.clone(),
				stable: game.stable,
				loaders: loaders
					.iter()
					.map(|loader| LoaderVersion {
						id: loader.version.clone(),
						url: crate::utils::format_url(&format!(
							"ornithe/v{format_version}/versions/{}/{}.json",
							escape(&game.version),
							loader.version
						)),
						stable: loader.stable,
					})
					.collect(),
			})
			.collect(),
		libraries_pinned: true,
	};

	upload_files.insert(
		manifest_path,
		crate::utils::UploadFile {
			file: Bytes::from(serde_json::to_vec(&manifest)?),
			content_type: Some("application/json".to_string()),
		},
	);

	Ok(())
}

fn changed_versions<'a>(
	existing: Option<&Manifest>,
	loaders: &'a [OrnitheVersion],
	intermediaries: &'a [OrnitheVersion],
) -> (Vec<&'a OrnitheVersion>, Vec<&'a OrnitheVersion>) {
	let Some(existing) = existing else {
		return (loaders.iter().collect(), intermediaries.iter().collect());
	};

	(
		loaders
			.iter()
			.filter(|loader| {
				!existing
					.game_versions
					.iter()
					.any(|game| game.loaders.iter().any(|x| x.id == loader.version))
			})
			.collect(),
		intermediaries
			.iter()
			.filter(|game| !existing.game_versions.iter().any(|x| x.id == game.version))
			.collect(),
	)
}

#[tracing::instrument(skip(semaphore, mirror_artifacts))]
async fn fetch_game_libraries(
	game: &OrnitheVersion,
	semaphore: &Arc<Semaphore>,
	hashes: &crate::utils::LibraryHashes,
	mirror_artifacts: &crate::MirrorArtifacts,
) -> crate::utils::Result<Vec<Library>> {
	let mut libraries = crate::utils::fetch_json::<Vec<Library>>(
		&format!(
			"{META_URL}/gen{GENERATION}/libraries/{}",
			escape(&game.version)
		),
		semaphore,
	)
	.await?;
	let manifest = crate::utils::fetch_json::<GameVersionManifest>(
		&format!(
			"{MC_VERSIONS_URL}/gen{GENERATION}/version/manifest/{}.json",
			escape(&game.version)
		),
		semaphore,
	)
	.await?;

	libraries.extend(manifest.libraries.into_iter().filter(is_upgraded_lwjgl));

	for library in &mut libraries {
		crate::utils::pin_library(
			library,
			"https://libraries.minecraft.net/",
			hashes,
			semaphore,
			mirror_artifacts,
		)
		.await?;
	}

	crate::utils::insert_mirrored_artifact(
		&game.maven,
		None,
		vec![MAVEN_URL.to_string()],
		false,
		mirror_artifacts,
	)?;

	Ok(libraries)
}

fn is_upgraded_lwjgl(library: &Library) -> bool {
	library.name.contains("lwjgl")
		&& library.downloads.as_ref().is_some_and(|downloads| {
			downloads
				.artifact
				.iter()
				.chain(downloads.classifiers.iter().flat_map(|x| x.values()))
				.any(|download| !download.url.starts_with("https://libraries.minecraft.net/"))
		})
}

fn legacy_fabric_lwjgl(library: &Library) -> Option<&str> {
	library
		.name
		.strip_prefix("org.lwjgl.lwjgl:")?
		.rsplit(':')
		.next()
		.filter(|version| version.contains("+legacyfabric."))
}

fn add_windows_arm64(game_libraries: &mut HashMap<String, Vec<Library>>) -> bool {
	let mut changed = false;

	for library in game_libraries.values_mut().flatten() {
		if legacy_fabric_lwjgl(library).is_none() {
			continue;
		}
		let Some(natives) = &mut library.natives else {
			continue;
		};
		let Some(windows) = natives.get(&Os::Windows).cloned() else {
			continue;
		};
		changed |= natives.insert(Os::WindowsArm64, windows.clone()) != Some(windows);
	}

	changed
}

async fn upgrade_lwjgl(
	game_libraries: &mut HashMap<String, Vec<Library>>,
	latest: &str,
	semaphore: &Arc<Semaphore>,
) -> crate::utils::Result<()> {
	let mut files = HashMap::<String, (String, u32)>::new();

	for library in game_libraries.values_mut().flatten() {
		let Some(old) = legacy_fabric_lwjgl(library)
			.filter(|version| *version != latest)
			.map(str::to_string)
		else {
			continue;
		};

		library.name = library.name.replace(&old, latest);
		let Some(downloads) = &mut library.downloads else {
			continue;
		};

		for download in downloads.artifact.iter_mut().chain(
			downloads
				.classifiers
				.iter_mut()
				.flat_map(HashMap::values_mut),
		) {
			download.path = download.path.as_ref().map(|x| x.replace(&old, latest));
			// The cached url may already point at our mirror, which has no copy of the new version yet
			download.url = match &download.path {
				Some(path) => format!("{LEGACY_FABRIC_MAVEN}{path}"),
				None => download.url.replace(&old, latest),
			};

			if !files.contains_key(&download.url) {
				let bytes = crate::utils::download_file(&download.url, None, semaphore).await?;
				let size = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
				files.insert(
					download.url.clone(),
					(crate::utils::sha1_async(bytes).await?, size),
				);
			}

			(download.sha1, download.size) = files[&download.url].clone();
		}
	}

	Ok(())
}

/// Ornithe edits a version's library list without bumping anything we track, so cached
/// lists go stale. Probe one version per run and refetch every list when it differs.
// ponytail: only the template version is probed; a change that skips 1.8.9 waits for a format bump
async fn template_libraries_changed(
	game_libraries: &HashMap<String, Vec<Library>>,
	semaphore: &Arc<Semaphore>,
) -> crate::utils::Result<bool> {
	let Some(cached) = game_libraries.get(TEMPLATE_GAME_VERSION) else {
		return Ok(false);
	};
	let fresh = crate::utils::fetch_json::<Vec<Library>>(
		&format!("{META_URL}/gen{GENERATION}/libraries/{TEMPLATE_GAME_VERSION}"),
		semaphore,
	)
	.await?;

	Ok(library_names(&fresh) != library_names(cached))
}

/// LWJGL is excluded: the cached list carries the upgraded copies from the version manifest.
fn library_names(libraries: &[Library]) -> std::collections::HashSet<&str> {
	libraries
		.iter()
		.map(|library| library.name.as_str())
		.filter(|name| !name.starts_with("org.lwjgl"))
		.collect()
}

fn needs_mirror(url: &str) -> bool {
	!url.starts_with("https://libraries.minecraft.net/")
		&& !url.starts_with(&crate::utils::format_url("maven/"))
}

fn unmirrored_downloads(library: &Library) -> bool {
	library.downloads.as_ref().is_some_and(|downloads| {
		downloads
			.artifact
			.iter()
			.chain(downloads.classifiers.iter().flat_map(HashMap::values))
			.any(|download| needs_mirror(&download.url))
	})
}

/// Points full-url downloads (Legacy Fabric LWJGL) at our maven and queues the upload.
fn mirror_downloads(
	library: &mut Library,
	mirror_artifacts: &crate::MirrorArtifacts,
) -> crate::utils::Result<()> {
	let Some(downloads) = &mut library.downloads else {
		return Ok(());
	};

	let artifact = downloads
		.artifact
		.iter_mut()
		.map(|x| (library.name.clone(), x));
	let classifiers = downloads
		.classifiers
		.iter_mut()
		.flat_map(|x| x.iter_mut())
		.map(|(classifier, x)| (format!("{}:{classifier}", library.name), x));

	for (coordinate, download) in artifact.chain(classifiers) {
		if !needs_mirror(&download.url) {
			continue;
		}

		crate::utils::insert_mirrored_artifact(
			&coordinate,
			Some(download.sha1.clone()),
			vec![download.url.clone()],
			true,
			mirror_artifacts,
		)?;
		download.url = crate::utils::format_url(&format!(
			"maven/{}",
			interfrost::utils::get_path_from_artifact(&coordinate)?
		));
	}

	Ok(())
}

fn build_profile(
	base: &PartialVersionInfo,
	game: &OrnitheVersion,
	libraries: &[Library],
) -> PartialVersionInfo {
	PartialVersionInfo {
		id: base.id.replace(TEMPLATE_GAME_VERSION, &game.version),
		inherits_from: game.version.clone(),
		release_time: base.release_time,
		time: base.time,
		main_class: base.main_class.clone(),
		minecraft_arguments: base.minecraft_arguments.clone(),
		arguments: Some(retarget_arguments(base.arguments.clone(), &game.version)),
		java_version: java_version(&game.version).or_else(|| base.java_version.clone()),
		libraries: base
			.libraries
			.iter()
			.cloned()
			.chain(std::iter::once(Library {
				downloads: None,
				extract: None,
				name: game.maven.clone(),
				url: Some(crate::utils::format_url("maven/")),
				natives: None,
				rules: None,
				checksums: None,
				include_in_classpath: true,
				downloadable: true,
			}))
			.chain(libraries.iter().cloned())
			.collect(),
		type_: base.type_,
		data: None,
		processors: None,
	}
}

fn java_version(game_version: &str) -> Option<JavaVersion> {
	JAVA_OVERRIDES
		.iter()
		.find(|(version, ..)| *version == game_version)
		.map(|(_, major_version, component)| JavaVersion {
			component: (*component).to_string(),
			major_version: *major_version,
		})
}

fn retarget_arguments(
	arguments: Option<HashMap<ArgumentType, Vec<Argument>>>,
	game_version: &str,
) -> HashMap<ArgumentType, Vec<Argument>> {
	const FLAG: &str = "-Dfabric.gameVersion=";

	let mut arguments = arguments.unwrap_or_default();
	let jvm = arguments.entry(ArgumentType::Jvm).or_default();
	let flag = Argument::Normal(format!("{FLAG}{game_version}"));

	if let Some(existing) = jvm
		.iter_mut()
		.find(|argument| matches!(argument, Argument::Normal(x) if x.starts_with(FLAG)))
	{
		*existing = flag;
	} else {
		jvm.push(flag);
	}

	for os in [Os::Osx, Os::OsxArm64] {
		jvm.push(Argument::Ruled {
			rules: vec![Rule {
				action: RuleAction::Allow,
				os: Some(OsRule {
					name: Some(os),
					version: None,
					arch: None,
				}),
				features: None,
			}],
			value: ArgumentValue::Single(FIRST_THREAD.to_string()),
		});
	}

	if let Some(java) = java_version(game_version) {
		disable_base64_intrinsics(&mut arguments, java.major_version);
	}

	arguments
}

fn disables_base64_intrinsics(arguments: Option<&HashMap<ArgumentType, Vec<Argument>>>) -> bool {
	arguments
		.iter()
		.filter_map(|arguments| arguments.get(&ArgumentType::Jvm))
		.flatten()
		.any(|argument| matches!(argument, Argument::Normal(x) if x == DISABLE_BASE64_INTRINSICS))
}

fn starts_on_first_thread(profile: &PartialVersionInfo, os: &Os) -> bool {
	profile
		.arguments
		.iter()
		.filter_map(|arguments| arguments.get(&ArgumentType::Jvm))
		.flatten()
		.any(|argument| {
			matches!(
				argument,
				Argument::Ruled { rules, value: ArgumentValue::Single(flag) }
					if flag == FIRST_THREAD
						&& rules.iter().any(|rule| {
							rule.os.as_ref().and_then(|x| x.name.as_ref()) == Some(os)
						})
			)
		})
}

#[derive(Deserialize, Debug, Clone)]
struct OrnitheVersion {
	pub version: String,
	pub maven: String,
	#[serde(default)]
	pub stable: bool,
}

#[derive(Deserialize, Debug)]
struct XmlMetadata {
	versioning: XmlVersioning,
}

#[derive(Deserialize, Debug)]
struct XmlVersioning {
	release: String,
}

#[derive(Deserialize, Debug)]
struct GameVersionManifest {
	pub libraries: Vec<Library>,
}

#[cfg(test)]
mod tests {
	use super::*;

	const BASE_PROFILE: &str = r#"{
		"id": "fabric-loader-0.19.5-1.8.9-ornithe-gen2",
		"inheritsFrom": "1.8.9-vanilla",
		"releaseTime": "2026-09-08T08:38:27+0200",
		"time": "2026-09-08T08:38:27+0200",
		"type": "release",
		"mainClass": "net.fabricmc.loader.impl.launch.knot.KnotClient",
		"arguments": {
			"jvm": ["-Dfabric.fixPackageAccess=true", "-Dfabric.gameVersion=1.8.9"],
			"game": []
		},
		"libraries": [{ "name": "net.fabricmc:fabric-loader:0.19.5", "url": "https://maven.fabricmc.net/" }]
	}"#;

	fn base_url() {
		static ONCE: std::sync::Once = std::sync::Once::new();
		ONCE.call_once(|| unsafe { std::env::set_var("BASE_URL", "https://meta.example") });
	}

	fn game(version: &str) -> OrnitheVersion {
		OrnitheVersion {
			version: version.to_string(),
			maven: format!("net.ornithemc:calamus-intermediary-gen2:{version}"),
			stable: true,
		}
	}

	fn jvm_arguments(profile: &PartialVersionInfo) -> Vec<String> {
		profile.arguments.as_ref().unwrap()[&ArgumentType::Jvm]
			.iter()
			.filter_map(|argument| match argument {
				Argument::Normal(x) => Some(x.clone()),
				Argument::Ruled { .. } => None,
			})
			.collect()
	}

	#[test]
	fn only_versions_the_manifest_is_missing_are_regenerated() {
		let loaders = vec![game("0.19.5"), game("0.19.4")];
		let intermediaries = vec![game("1.8.9"), game("b1.7.3")];
		let names = |versions: Vec<&OrnitheVersion>| {
			versions
				.into_iter()
				.map(|x| x.version.clone())
				.collect::<Vec<_>>()
		};

		let (new_loaders, new_games) = changed_versions(None, &loaders, &intermediaries);
		assert_eq!(names(new_loaders), ["0.19.5", "0.19.4"]);
		assert_eq!(names(new_games), ["1.8.9", "b1.7.3"]);

		let existing = serde_json::from_str::<Manifest>(
			r#"{"gameVersions": [
				{ "id": "1.8.9", "stable": true, "loaders": [
					{ "id": "0.19.4", "url": "https://meta.example/1.8.9/0.19.4.json", "stable": false }
				]}
			]}"#,
		)
		.unwrap();

		let (new_loaders, new_games) = changed_versions(Some(&existing), &loaders, &intermediaries);
		assert_eq!(names(new_loaders), ["0.19.5"]);
		assert_eq!(names(new_games), ["b1.7.3"]);

		let (new_loaders, new_games) =
			changed_versions(Some(&existing), &loaders[1..], &intermediaries[..1]);
		assert!(new_loaders.is_empty() && new_games.is_empty());
	}

	#[test]
	fn a_profile_is_retargeted_at_another_game_version() {
		base_url();
		let base = serde_json::from_str::<PartialVersionInfo>(BASE_PROFILE).unwrap();
		let extra = serde_json::from_str::<Vec<Library>>(
			r#"[{ "name": "com.google.code.gson:gson:2.10", "url": "https://libraries.minecraft.net/" }]"#,
		)
		.unwrap();
		let profile = build_profile(&base, &game("b1.7.3"), &extra);

		assert_eq!(profile.inherits_from, "b1.7.3");
		assert_eq!(profile.id, "fabric-loader-0.19.5-b1.7.3-ornithe-gen2");
		assert_eq!(
			jvm_arguments(&profile),
			[
				"-Dfabric.fixPackageAccess=true",
				"-Dfabric.gameVersion=b1.7.3"
			]
		);

		let libraries = profile
			.libraries
			.iter()
			.map(|library| library.name.as_str())
			.collect::<Vec<_>>();
		assert_eq!(
			libraries,
			[
				"net.fabricmc:fabric-loader:0.19.5",
				"net.ornithemc:calamus-intermediary-gen2:b1.7.3",
				"com.google.code.gson:gson:2.10"
			]
		);
	}

	#[test]
	fn macos_starts_on_the_first_thread() {
		base_url();
		let base = serde_json::from_str::<PartialVersionInfo>(BASE_PROFILE).unwrap();
		let profile = build_profile(&base, &game("1.8.9"), &[]);

		assert!(starts_on_first_thread(&profile, &Os::Osx));
		assert!(starts_on_first_thread(&profile, &Os::OsxArm64));
		assert!(!starts_on_first_thread(&profile, &Os::Windows));
		assert!(!starts_on_first_thread(&profile, &Os::Linux));

		let json = serde_json::to_string(&profile).unwrap();
		assert!(json.contains(r#""name":"osx-arm64""#));
	}

	#[test]
	fn only_java_17_overrides_disable_base64_intrinsics() {
		base_url();
		let base = serde_json::from_str::<PartialVersionInfo>(BASE_PROFILE).unwrap();
		let flagged = |version| {
			disables_base64_intrinsics(build_profile(&base, &game(version), &[]).arguments.as_ref())
		};

		assert!(flagged("1.8.9"));
		assert!(!flagged("1.5.2"));
	}

	#[test]
	fn only_overridden_game_versions_state_a_java_version() {
		base_url();
		let base = serde_json::from_str::<PartialVersionInfo>(BASE_PROFILE).unwrap();

		let profile = build_profile(&base, &game("1.8.9"), &[]);
		assert_eq!(
			profile.java_version.map(|java| java.major_version),
			Some(25)
		);

		let profile = build_profile(&base, &game("b1.7.3"), &[]);
		assert!(profile.java_version.is_none());
	}

	#[test]
	fn a_profile_without_the_flag_is_given_one() {
		base_url();
		let mut base = serde_json::from_str::<PartialVersionInfo>(BASE_PROFILE).unwrap();
		base.arguments = None;

		let profile = build_profile(&base, &game("1.5.2"), &[]);
		assert_eq!(jvm_arguments(&profile), ["-Dfabric.gameVersion=1.5.2"]);
	}

	#[test]
	fn only_lwjgl_ornithe_replaced_is_taken_from_a_game_version_manifest() {
		let manifest = serde_json::from_str::<GameVersionManifest>(
			r#"{"libraries": [
				{
					"name": "org.lwjgl.lwjgl:lwjgl:2.9.0",
					"downloads": { "artifact": { "sha1": "a", "size": 1, "url": "https://libraries.minecraft.net/org/lwjgl/lwjgl/lwjgl/2.9.0/lwjgl-2.9.0.jar" } }
				},
				{
					"name": "org.lwjgl.lwjgl:lwjgl:2.9.4+legacyfabric.15",
					"downloads": { "artifact": { "sha1": "b", "size": 2, "url": "https://maven.legacyfabric.net/org/lwjgl/lwjgl/lwjgl/2.9.4+legacyfabric.15/lwjgl-2.9.4+legacyfabric.15.jar" } }
				},
				{
					"name": "com.google.guava:guava:17.0",
					"downloads": { "artifact": { "sha1": "c", "size": 3, "url": "https://maven.legacyfabric.net/com/google/guava/guava/17.0/guava-17.0.jar" } }
				}
			]}"#,
		)
		.unwrap();

		let taken = manifest
			.libraries
			.into_iter()
			.filter(is_upgraded_lwjgl)
			.map(|library| library.name)
			.collect::<Vec<_>>();
		assert_eq!(taken, ["org.lwjgl.lwjgl:lwjgl:2.9.4+legacyfabric.15"]);
	}

	#[tokio::test]
	#[ignore = "hits ornithe's servers"]
	async fn live_ornithe_metadata_still_parses() {
		base_url();
		let semaphore = Arc::new(Semaphore::new(10));
		let mirror_artifacts = crate::MirrorArtifacts::new();

		let loaders = crate::utils::fetch_json::<Vec<OrnitheVersion>>(
			&format!("{META_URL}/gen{GENERATION}/fabric-loader"),
			&semaphore,
		)
		.await
		.unwrap();
		let intermediaries = crate::utils::fetch_json::<Vec<OrnitheVersion>>(
			&format!("{META_URL}/gen{GENERATION}/intermediary"),
			&semaphore,
		)
		.await
		.unwrap();

		assert!(!loaders.is_empty() && !intermediaries.is_empty());
		let hashes = crate::utils::LibraryHashes::new();

		crate::utils::fetch_json::<PartialVersionInfo>(
			&format!(
				"{META_URL}/gen{GENERATION}/fabric-loader/{TEMPLATE_GAME_VERSION}/{}/profile/json",
				loaders[0].version
			),
			&semaphore,
		)
		.await
		.unwrap();

		let awkward = intermediaries
			.iter()
			.find(|game| game.version.contains(' '))
			.expect("a game version with a space in its id");

		for game in intermediaries
			.iter()
			.step_by(40)
			.chain(std::iter::once(awkward))
		{
			fetch_game_libraries(game, &semaphore, &hashes, &mirror_artifacts)
				.await
				.unwrap_or_else(|err| panic!("{}: {err}", game.version));
		}
	}

	#[tokio::test]
	#[ignore = "hits legacy fabric's maven"]
	async fn legacy_fabric_lwjgl_is_upgraded_to_the_latest_release() {
		let semaphore = Arc::new(Semaphore::new(10));
		let latest = crate::utils::fetch_xml::<XmlMetadata>(LWJGL_METADATA_URL, &semaphore)
			.await
			.unwrap()
			.versioning
			.release;
		let mut game_libraries = HashMap::from([(
			"1.8.9".to_string(),
			serde_json::from_str::<Vec<Library>>(
				r#"[
					{
						"name": "org.lwjgl.lwjgl:lwjgl-platform:2.9.4+legacyfabric.15",
						"downloads": { "classifiers": { "natives-osx": { "path": "org/lwjgl/lwjgl/lwjgl-platform/2.9.4+legacyfabric.15/lwjgl-platform-2.9.4+legacyfabric.15-natives-osx.jar", "sha1": "a", "size": 1, "url": "https://meta.example/maven/org/lwjgl/lwjgl/lwjgl-platform/2.9.4+legacyfabric.15/lwjgl-platform-2.9.4+legacyfabric.15-natives-osx.jar" } } }
					},
					{
						"name": "com.paulscode:librarylwjglopenal:20100824",
						"downloads": { "artifact": { "sha1": "b", "size": 2, "url": "https://libraries.minecraft.net/com/paulscode/librarylwjglopenal/20100824/librarylwjglopenal-20100824.jar" } }
					}
				]"#,
			)
			.unwrap(),
		)]);

		upgrade_lwjgl(&mut game_libraries, &latest, &semaphore)
			.await
			.unwrap();

		let [platform, openal] = game_libraries["1.8.9"].as_slice() else {
			panic!("libraries were added or removed");
		};
		assert_eq!(legacy_fabric_lwjgl(platform), Some(latest.as_str()));
		let natives = &platform
			.downloads
			.as_ref()
			.unwrap()
			.classifiers
			.as_ref()
			.unwrap()["natives-osx"];
		assert!(natives.url.contains(&latest) && natives.path.as_ref().unwrap().contains(&latest));
		assert_eq!(natives.sha1.len(), 40);
		assert!(natives.size > 1);
		assert_eq!(
			openal
				.downloads
				.as_ref()
				.unwrap()
				.artifact
				.as_ref()
				.unwrap()
				.sha1,
			"b"
		);
	}

	#[test]
	fn legacy_fabric_downloads_are_mirrored() {
		base_url();
		let mirror_artifacts = crate::MirrorArtifacts::new();
		let mut library = serde_json::from_str::<Library>(
			r#"{
				"name": "org.lwjgl.lwjgl:lwjgl-platform:2.9.4+legacyfabric.18",
				"downloads": {
					"artifact": { "sha1": "a", "size": 1, "url": "https://maven.legacyfabric.net/org/lwjgl/lwjgl/lwjgl-platform/2.9.4+legacyfabric.18/lwjgl-platform-2.9.4+legacyfabric.18.jar" },
					"classifiers": {
						"natives-osx": { "sha1": "b", "size": 2, "url": "https://maven.legacyfabric.net/org/lwjgl/lwjgl/lwjgl-platform/2.9.4+legacyfabric.18/lwjgl-platform-2.9.4+legacyfabric.18-natives-osx.jar" },
						"natives-linux": { "sha1": "c", "size": 3, "url": "https://libraries.minecraft.net/org/lwjgl/lwjgl/lwjgl-platform/2.9.4+legacyfabric.18/lwjgl-platform-2.9.4+legacyfabric.18-natives-linux.jar" }
					}
				}
			}"#,
		)
		.unwrap();
		assert!(unmirrored_downloads(&library));

		mirror_downloads(&mut library, &mirror_artifacts).unwrap();

		let downloads = library.downloads.as_ref().unwrap();
		let classifiers = downloads.classifiers.as_ref().unwrap();
		let natives = "org/lwjgl/lwjgl/lwjgl-platform/2.9.4+legacyfabric.18/lwjgl-platform-2.9.4+legacyfabric.18-natives-osx.jar";
		assert_eq!(
			classifiers["natives-osx"].url,
			format!("https://meta.example/maven/{natives}")
		);
		assert!(
			classifiers["natives-linux"]
				.url
				.starts_with("https://libraries.minecraft.net/")
		);
		assert_eq!(
			downloads.artifact.as_ref().unwrap().url,
			"https://meta.example/maven/org/lwjgl/lwjgl/lwjgl-platform/2.9.4+legacyfabric.18/lwjgl-platform-2.9.4+legacyfabric.18.jar"
		);
		let (sha1, mirrors) = mirror_artifacts
			.get(natives)
			.map(|x| {
				let mirrors = x
					.mirrors
					.iter()
					.map(|m| (m.path.clone(), m.entire_url))
					.collect::<Vec<_>>();
				(x.sha1.clone(), mirrors)
			})
			.unwrap();
		assert_eq!(sha1.as_deref(), Some("b"));
		assert_eq!(
			mirrors,
			[(format!("https://maven.legacyfabric.net/{natives}"), true)]
		);
		assert_eq!(mirror_artifacts.len(), 2);
		assert!(!unmirrored_downloads(&library));
	}

	#[test]
	fn library_lists_compare_without_lwjgl() {
		let names = |json: &str| serde_json::from_str::<Vec<Library>>(json).unwrap();
		let cached = names(
			r#"[{ "name": "com.google.code.gson:gson:2.10" }, { "name": "org.lwjgl.lwjgl:lwjgl:2.9.4+legacyfabric.18" }]"#,
		);
		let same = names(r#"[{ "name": "com.google.code.gson:gson:2.10" }]"#);
		let added = names(
			r#"[{ "name": "com.google.code.gson:gson:2.10" }, { "name": "com.mojang:brigadier:1.3.11" }]"#,
		);
		assert_eq!(library_names(&same), library_names(&cached));
		assert_ne!(library_names(&added), library_names(&cached));
	}

	#[test]
	fn legacy_fabric_natives_gain_windows_arm64_once() {
		let mut game_libraries = HashMap::from([(
			"1.8.9".to_string(),
			serde_json::from_str::<Vec<Library>>(
				r#"[
					{ "name": "org.lwjgl.lwjgl:lwjgl-platform:2.9.4+legacyfabric.15", "natives": { "windows": "natives-windows" } },
					{ "name": "net.java.jinput:jinput-platform:2.0.5", "natives": { "windows": "natives-windows" } }
				]"#,
			)
			.unwrap(),
		)]);

		assert!(add_windows_arm64(&mut game_libraries));
		assert!(!add_windows_arm64(&mut game_libraries));

		let [lwjgl, jinput] = game_libraries["1.8.9"].as_slice() else {
			panic!("libraries were added or removed");
		};
		assert_eq!(
			lwjgl.natives.as_ref().unwrap()[&Os::WindowsArm64],
			"natives-windows"
		);
		assert!(
			!jinput
				.natives
				.as_ref()
				.unwrap()
				.contains_key(&Os::WindowsArm64)
		);
	}

	#[tokio::test]
	async fn a_library_that_names_its_own_files_is_not_mirrored() {
		let mirror_artifacts = crate::MirrorArtifacts::new();
		let mut library = serde_json::from_str::<Library>(
			r#"{
				"name": "org.lwjgl.lwjgl:lwjgl-platform:2.9.4+legacyfabric.15",
				"downloads": { "classifiers": { "natives-osx": { "sha1": "a", "size": 1, "url": "https://maven.legacyfabric.net/lwjgl-platform-natives-osx.jar" } } }
			}"#,
		)
		.unwrap();

		crate::utils::pin_library(
			&mut library,
			MAVEN_URL,
			&crate::utils::LibraryHashes::new(),
			&Arc::new(Semaphore::new(1)),
			&mirror_artifacts,
		)
		.await
		.unwrap();
		assert!(mirror_artifacts.is_empty());
		assert!(library.url.is_none());
	}
}

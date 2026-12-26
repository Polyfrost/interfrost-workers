use crate::utils::prelude::*;
use futures::io::Cursor;
use indexmap::IndexMap;
use interfrost::api::modded::PartialVersionInfo;
use interfrost::utils::get_path_from_artifact;
use itertools::Itertools;
use std::collections::HashSet;

/// # I HATE FORGE I HATE FORGE
#[tracing::instrument(skip(semaphore, upload_files, mirror_artifacts))]
pub async fn fetch_forge(
	semaphore: Arc<Semaphore>,
	upload_files: &DashMap<String, crate::utils::UploadFile>,
	mirror_artifacts: &DashMap<String, crate::utils::MirrorArtifact>,
) -> Result<(), crate::utils::Error> {
	let forge_manifest = crate::utils::fetch_json::<IndexMap<String, Vec<String>>>(
		"https://files.minecraftforge.net/net/minecraftforge/forge/maven-metadata.json",
		&semaphore,
	)
	.await?;

	let mut format_version = 0;

	// forge versions can be in these formats:
	// 1.9-12.16.0.1886-failtests
	// 1.9-12.16.0-1886
	// 1.9-12.16.0.1880-1.9
	// 1.14.4-28.1.30
	let forge_versions = forge_manifest.into_iter().flat_map(|(game_version, versions)| versions.into_iter().map(|loader_version| {
        // this forge version formats to get the actual forge version. Ex: `1.15.2-31.1.87` -> `31.1.87`
        let version_split = loader_version.split('-').nth(1).unwrap_or(&loader_version).to_string();

        // forge has three installer formats:
        // - format zero (currently unsupported): forge legacy (pre-1.5.2) (binary patch method)
        //   installation: download patch, download minecraft client JAR. combines patch and client JAR and deletes META-INF/.
        //      (pre-1.3-2) client URL: https://maven.minecraftforge.net/net/minecraftforge/forge/{version}/forge-{version}-client.zip
        //      (pre-1.3-2) server URL: https://maven.minecraftforge.net/net/minecraftforge/forge/{version}/forge-{version}-server.zip
        //      (1.3-2-onwards) universal URL: https://maven.minecraftforge.net/net/minecraftforge/forge/{version}/forge-{version}-universal.zip
        // - format one: forge installer legacy (1.5.2~1.12.2~)
        //     installation: extracts install_profile.json from archive. "versionInfo" is the profile's version info. converts it to the modern format
        //     extracts forge library from archive; path is at "install"."path"
        // - format two: forge installer modern (~1.12.2-latest) (processors)
        //     installation: extracts install_profile.json from archive. extracts version.json from archive. combi es the two and extract all libraries
        //     which are embedded into the installer jar.
        //     upload, and leave processors job to the launchers
        if format_version != 1 && &*version_split == "7.8.0.684" {
            format_version = 1;
        } else if format_version != 2 && &*version_split == "14.23.5.2851" {
            format_version = 2;
        }

        ForgeVersion {
            format_version,
            installer_url: format!("https://maven.minecraftforge.net/net/minecraftforge/forge/{loader_version}/forge-{loader_version}-installer.jar"),
            raw: loader_version,
            loader_version: version_split,
            game_version: game_version.clone(),
        }
    })
        .collect::<Vec<_>>())
        .filter(|x| x.format_version != 0) // todo: support format version zero (see above)
        .filter(|x| {
            // these forge versions are broken and cannot be installed
            const BLACKLIST : &[&str] = &[
                "1.12.2-14.23.5.2851", // mismatched `data` field type
                "1.6.1-8.9.0.749", // malformed archive
                "1.6.1-8.9.0.751", // malformed archive
                "1.6.4-9.11.1.960", // malformed archive
                "1.6.4-9.11.1.961", // malformed archive
                "1.6.4-9.11.1.963", // malformed archive
                "1.6.4-9.11.1.964", // malformed archive
            ];

            !BLACKLIST.contains(&&*x.raw)
        })
        .collect::<Vec<_>>();

	fetch(
		interfrost::api::modded::CURRENT_FORGE_FORMAT_VERSION,
		"forge",
		"https://maven.minecraftforge.net/",
		forge_versions,
		semaphore,
		upload_files,
		mirror_artifacts,
	)
	.await
}

#[derive(Debug, Deserialize)]
struct XmlMetadata {
	versioning: XmlVersioning,
}

#[derive(Debug, Deserialize)]
struct XmlVersioning {
	versions: XmlVersions,
}

#[derive(Debug, Deserialize)]
struct XmlVersions {
	version: Vec<String>,
}

#[tracing::instrument(skip(semaphore, upload_files, mirror_artifacts))]
pub async fn fetch_neo(
	semaphore: Arc<Semaphore>,
	upload_files: &DashMap<String, crate::utils::UploadFile>,
	mirror_artifacts: &DashMap<String, crate::utils::MirrorArtifact>,
) -> crate::utils::Result<()> {
	let forge_versions = crate::utils::fetch_xml::<XmlMetadata>(
		"https://maven.neoforged.net/releases/net/neoforged/forge/maven-metadata.xml",
		&semaphore,
	)
	.await?;
	let neo_versions = crate::utils::fetch_xml::<XmlMetadata>(
		"https://maven.neoforged.net/releases/net/neoforged/neoforge/maven-metadata.xml",
		&semaphore,
	)
	.await?;

	let parsed_versions = forge_versions.versioning.versions.version.into_iter().map(|loader_version| {
        // neoforge(forge) versions can be in these formats: `1.20.1-47.1.74` and `47.1.82`
        // this parses them to get the actual Forge version. e.g. `1.20.1-47.1.74` -> `47.1.74`
        let version_split = loader_version.split('-').nth(1).unwrap_or(&loader_version).to_string();

        Ok(ForgeVersion {
            format_version: 2,
            installer_url: format!("https://maven.neoforged.net/releases/net/neoforged/forge/{loader_version}/forge-{loader_version}-installer.jar"),
            raw: loader_version,
            loader_version: version_split,
            game_version: "1.20.1".to_string(), // all neoforge(forge) versions are for 1.20.1
        })
    }).chain(neo_versions.versioning.versions.version.into_iter().map(|loader_version| {
        let mut parts = loader_version.split('.');

        // neoforge(neo) versions are in either of these formats:
        // - `20.2.29-beta`, `20.6.119`
        // - `26.1.0.10-beta`, `26.1.0.16`
        //
        // the first format is for 1.x minecraft versions, where the first number is the major
        // mc version, the second is the minor mc version, and the third is the neoforge version.
        //
        // the second format is for year-based minecraft versions, where the first three numbers
        // are the minecraft version (year.release.hotfix), and the fourth is the neoforge release.
        let major_or_year = parts.next().ok_or_else(
            || crate::utils::ErrorKind::InvalidInput(format!("unable to find major game version for neoforge {loader_version}"))
        )?;

        let minor = parts.next().ok_or_else(
            || crate::utils::ErrorKind::InvalidInput(format!("Unable to find minor game version for NeoForge {loader_version}"))
        )?;

        let major_or_year = major_or_year.parse::<u32>()?;

        let game_version = match major_or_year {
            // year-based mc versions started in 2026
            26.. => {
                let hotfix = parts.next().ok_or_else(
                    || crate::utils::ErrorKind::InvalidInput(format!("unable to find hotfix version for neoforge {loader_version}"))
                )?;

                if hotfix == "0" {
                    format!("{major_or_year}.{minor}")
                } else {
                    format!("{major_or_year}.{minor}.{hotfix}")
                }
            }
            ..26 if minor == "0" => format!("1.{major_or_year}"),
            ..26 => format!("1.{major_or_year}.{minor}"),
        };

        Ok(ForgeVersion {
            format_version: 2,
            installer_url: format!("https://maven.neoforged.net/releases/net/neoforged/neoforge/{loader_version}/neoforge-{loader_version}-installer.jar"),
            loader_version: loader_version.clone(),
            raw: loader_version,
            game_version, // not all neoforge(neo) versions are for 1.20.1
        })
    }))
        .collect::<crate::utils::Result<Vec<_>>>()?;

	fetch(
		interfrost::api::modded::CURRENT_NEOFORGE_FORMAT_VERSION,
		"neo",
		"https://maven.neoforged.net/releases/",
		parsed_versions,
		semaphore,
		upload_files,
		mirror_artifacts,
	)
	.await
}

#[tracing::instrument(skip(forge_versions, semaphore, upload_files, mirror_artifacts))]
async fn fetch(
	format_version: usize,
	mod_loader: &str,
	maven_url: &str,
	forge_versions: Vec<ForgeVersion>,
	semaphore: Arc<Semaphore>,
	upload_files: &crate::UploadFiles,
	mirror_artifacts: &crate::MirrorArtifacts,
) -> crate::utils::Result<()> {
	tracing::info!("fetching forge mod loader metadata for {mod_loader}!");
	let existing_manifest = crate::utils::fetch_json::<interfrost::api::modded::Manifest>(
		&crate::utils::format_url(&format!("{mod_loader}/v{format_version}/manifest.json",)),
		&semaphore,
	)
	.await
	.ok();

	let in_manifest = |version: &ForgeVersion| {
		existing_manifest.as_ref().is_some_and(|manifest| {
			manifest.game_versions.iter().any(|x| {
				x.id == version.game_version
					&& x.loaders.iter().any(|x| x.id == version.loader_version)
			})
		})
	};

	let mut fetch_versions = versions_to_fetch(&forge_versions, in_manifest);
	let was_pinned = existing_manifest
		.as_ref()
		.is_none_or(|manifest| manifest.libraries_pinned);
	let unpinned = if was_pinned {
		Vec::new()
	} else {
		find_unpinned(
			&forge_versions,
			in_manifest,
			mod_loader,
			format_version,
			&semaphore,
		)
		.await
	};
	let repins = &unpinned[..unpinned.len().min(REPINS_PER_RUN)];
	fetch_versions.extend(repins);

	if !fetch_versions.is_empty() || !was_pinned {
		#[tracing::instrument(skip(raw, hashes, semaphore, upload_files, mirror_artifacts))]
		async fn read_forge_installer(
			raw: Bytes,
			loader: &ForgeVersion,
			maven_url: &str,
			mod_loader: &str,
			hashes: &crate::utils::LibraryHashes,
			semaphore: &Arc<Semaphore>,
			upload_files: &crate::UploadFiles,
			mirror_artifacts: &crate::MirrorArtifacts,
		) -> crate::utils::Result<PartialVersionInfo> {
			type ZipFileReader = async_zip::base::read::seek::ZipFileReader<Cursor<Bytes>>;
			tracing::trace!("reading forge installer for {}", loader.loader_version);

			let cursor = Cursor::new(raw);
			let mut zip = ZipFileReader::new(cursor).await?;

			#[tracing::instrument(skip(zip))]
			async fn read_file(
				zip: &mut ZipFileReader,
				file_name: &str,
			) -> crate::utils::Result<Option<Vec<u8>>> {
				let zip_index_option = zip
					.file()
					.entries()
					.iter()
					.position(|f| f.filename().as_str().unwrap_or_default() == file_name);

				if let Some(zip_index) = zip_index_option {
					let mut buffer = Vec::new();
					let mut reader = zip.reader_with_entry(zip_index).await?;
					reader.read_to_end_checked(&mut buffer).await?;

					Ok(Some(buffer))
				} else {
					Ok(None)
				}
			}

			#[tracing::instrument(skip(zip))]
			async fn read_json<T: DeserializeOwned>(
				zip: &mut ZipFileReader,
				file_name: &str,
			) -> crate::utils::Result<Option<T>> {
				if let Some(file) = read_file(zip, file_name).await? {
					Ok(Some(serde_json::from_slice(&file)?))
				} else {
					Ok(None)
				}
			}

			if loader.format_version == 1 {
				#[derive(Deserialize, Debug)]
				#[serde(rename_all = "camelCase")]
				struct ForgeInstallerProfileInstallDataV1 {
					// pub mirror_list: String,
					// pub target: String,
					/// Path to the Forge universal library
					pub file_path: String,
					// pub logo: String,
					// pub welcome: String,
					// pub version: String,
					/// Maven coordinates of the Forge universal library
					pub path: String,
					// pub profile_name: String,
					pub minecraft: String,
				}

				#[derive(Deserialize, Debug)]
				#[serde(rename_all = "camelCase")]
				struct ForgeInstallerProfileManifestV1 {
					pub id: String,
					pub libraries: Vec<interfrost::api::minecraft::Library>,
					pub main_class: Option<String>,
					pub minecraft_arguments: Option<String>,
					pub release_time: DateTime<Utc>,
					pub time: DateTime<Utc>,
					pub type_: interfrost::api::minecraft::VersionType,
					// pub assets: Option<String>,
					// pub inherits_from: Option<String>,
					// pub jar: Option<String>,
				}

				#[derive(Deserialize, Debug)]
				#[serde(rename_all = "camelCase")]
				struct ForgeInstallerProfileV1 {
					pub install: ForgeInstallerProfileInstallDataV1,
					pub version_info: ForgeInstallerProfileManifestV1,
				}

				let install_profile =
					read_json::<ForgeInstallerProfileV1>(&mut zip, "install_profile.json")
						.await?
						.ok_or_else(|| {
							crate::utils::ErrorKind::InvalidInput(format!(
								"No install_profile.json present for loader {}",
								loader.installer_url
							))
						})?;

				let forge_library = Bytes::from(
					read_file(&mut zip, &install_profile.install.file_path)
						.await?
						.ok_or_else(|| {
							crate::utils::ErrorKind::InvalidInput(format!(
								"No forge library present for loader {}",
								loader.installer_url
							))
						})?,
				);

				upload_files.insert(
					format!(
						"maven/{}",
						get_path_from_artifact(&install_profile.install.path)?
					),
					crate::utils::UploadFile {
						file: forge_library.clone(),
						content_type: None,
					},
				);

				let mut libraries = Vec::new();
				for mut lib in install_profile.version_info.libraries {
					if lib.name == install_profile.install.path {
						crate::utils::pin_uploaded(&mut lib, forge_library.clone()).await?;
						libraries.push(lib);
						continue;
					}

					// any non-forge libraries extracted are mirrored from other mavens,
					// unless the url doesn't exist or it is available on mojang's servers
					let sources = match lib.url.clone() {
						Some(url)
							if !url.is_empty()
								&& !url.contains("https://libraries.minecraft.net/") =>
						{
							vec![
								url,
								"https://maven.creeperhost.net/".to_string(),
								maven_url.to_string(),
							]
						}
						// copied from vanilla without the classifiers; keeping it would make
						// `merge_partial_version` drop vanilla's working entry
						_ if lib.natives.is_some() || lib.extract.is_some() => continue,
						_ => vec![
							"https://libraries.minecraft.net/".to_string(),
							"https://maven.creeperhost.net/".to_string(),
							maven_url.to_string(),
						],
					};
					crate::utils::pin_library_from(
						&mut lib,
						sources,
						hashes,
						semaphore,
						mirror_artifacts,
					)
					.await?;
					libraries.push(lib);
				}

				Ok(PartialVersionInfo {
					id: install_profile.version_info.id,
					inherits_from: install_profile.install.minecraft,
					release_time: install_profile.version_info.release_time,
					time: install_profile.version_info.time,
					main_class: install_profile.version_info.main_class,
					minecraft_arguments: install_profile.version_info.minecraft_arguments.clone(),
					java_version: None,
					arguments: install_profile.version_info.minecraft_arguments.map(|x| {
						std::iter::once(&(
							interfrost::api::minecraft::ArgumentType::Game,
							x.split(' ')
								.map(|x| {
									interfrost::api::minecraft::Argument::Normal(x.to_string())
								})
								.collect(),
						))
						.cloned()
						.collect()
					}),
					libraries,
					type_: install_profile.version_info.type_,
					data: None,
					processors: None,
				})
			} else if loader.format_version == 2 {
				#[derive(Deserialize, Debug)]
				#[serde(rename_all = "camelCase")]
				struct ForgeInstallerProfileV2 {
					// pub spec: i32,
					// pub profile: String,
					// pub version: String,
					// pub json: String,
					// pub path: Option<String>,
					// pub minecraft: String,
					pub data: HashMap<String, interfrost::api::modded::SidedDataEntry>,
					pub libraries: Vec<interfrost::api::minecraft::Library>,
					pub processors: Vec<interfrost::api::modded::Processor>,
				}

				async fn mirror_forge_library(
					mut zip: ZipFileReader,
					mut lib: interfrost::api::minecraft::Library,
					maven_url: &str,
					hashes: &crate::utils::LibraryHashes,
					semaphore: &Arc<Semaphore>,
					upload_files: &crate::UploadFiles,
					mirror_artifacts: &crate::MirrorArtifacts,
				) -> crate::utils::Result<interfrost::api::minecraft::Library> {
					let artifact_path = get_path_from_artifact(&lib.name)?;

					if let Some(ref mut artifact) =
						lib.downloads.as_mut().and_then(|x| x.artifact.as_mut())
					{
						if !artifact.url.is_empty() {
							crate::utils::insert_mirrored_artifact(
								&lib.name,
								Some(artifact.sha1.clone()),
								vec![artifact.url.clone()],
								true,
								mirror_artifacts,
							)?;

							artifact.url =
								crate::utils::format_url(&format!("maven/{artifact_path}"));

							return Ok(lib);
						}
					} else if let Some(url) = lib.url.clone().filter(|url| !url.is_empty()) {
						crate::utils::pin_library_from(
							&mut lib,
							vec![
								url,
								"https://libraries.minecraft.net/".to_string(),
								"https://maven.creeperhost.net/".to_string(),
								maven_url.to_string(),
							],
							hashes,
							semaphore,
							mirror_artifacts,
						)
						.await?;

						return Ok(lib);
					}

					// other libraries are generally available in the `maven/` directory
					// of the forge installer. if they don't exist yet, they are generated by a processor.
					let extract_path = format!("maven/{artifact_path}");
					if let Some(file) = read_file(&mut zip, &extract_path).await? {
						let file = Bytes::from(file);
						upload_files.insert(
							extract_path,
							crate::utils::UploadFile {
								file: file.clone(),
								content_type: None,
							},
						);

						lib.url = Some(crate::utils::format_url("maven/"));
						crate::utils::pin_uploaded(&mut lib, file).await?;
					} else {
						lib.downloadable = false;
					}

					Ok(lib)
				}

				let install_profile =
					read_json::<ForgeInstallerProfileV2>(&mut zip, "install_profile.json")
						.await?
						.ok_or_else(|| {
							crate::utils::ErrorKind::InvalidInput(format!(
								"No install_profile.json present for loader {}",
								loader.installer_url
							))
						})?;

				let mut version_info = read_json::<PartialVersionInfo>(&mut zip, "version.json")
					.await?
					.ok_or_else(|| {
						crate::utils::ErrorKind::InvalidInput(format!(
							"No version.json present for loader {}",
							loader.installer_url
						))
					})?;

				version_info.processors = Some(install_profile.processors);
				version_info
					.libraries
					.extend(install_profile.libraries.into_iter().map(|mut x| {
						x.include_in_classpath = false;

						x
					}));

				version_info.libraries =
					futures::future::try_join_all(version_info.libraries.into_iter().map(|lib| {
						mirror_forge_library(
							zip.clone(),
							lib,
							maven_url,
							hashes,
							semaphore,
							upload_files,
							mirror_artifacts,
						)
					}))
					.await?;

				// in forge modern installers, processors are run during the install process. some processors
				// are extracted from the installer jar. this function finds these files, extracts them, and uploads them
				// and registers them as libraries instead.
				// for example:
				// "BINPATCH": {
				//      "client": "/data/client.lzma",
				//      "server": "/data/server.lzma"
				//     },
				// becomes:
				// "BINPATCH": {
				//      "client": "[net.minecraftforge:forge:1.20.3-49.0.1:shim:client@lzma]",
				//      "server": "[net.minecraftforge:forge:1.20.3-49.0.1:shim:server@lzma]"
				// },
				// the resulting library is added to the profile's libraries
				let mut new_data = HashMap::new();
				for (key, entry) in install_profile.data {
					async fn extract_data(
						zip: &mut ZipFileReader,
						key: &str,
						value: &str,
						upload_files: &crate::UploadFiles,
						libs: &mut Vec<interfrost::api::minecraft::Library>,
						mod_loader: &str,
						version: &ForgeVersion,
					) -> crate::utils::Result<String> {
						let extract_file =
							Bytes::from(read_file(zip, &value[1..value.len()]).await?.ok_or_else(
								|| {
									crate::utils::ErrorKind::InvalidInput(format!(
										"Unable reading data key {key} at path {value}",
									))
								},
							)?);

						let file_name = value.split('/').next_back().ok_or_else(|| {
							crate::utils::ErrorKind::InvalidInput(format!(
								"Unable reading filename for data key {key} at path {value}",
							))
						})?;

						let mut file = file_name.split('.');
						let file_name = file.next().ok_or_else(|| {
							crate::utils::ErrorKind::InvalidInput(format!(
								"Unable reading filename only for data key {key} at path {value}",
							))
						})?;
						let ext = file.next().ok_or_else(|| {
							crate::utils::ErrorKind::InvalidInput(format!(
								"Unable reading extension only for data key {key} at path {value}",
							))
						})?;

						let path = format!(
							"org.polyfrost.meta:{}-installer-extracts:{}:{}@{}",
							mod_loader, version.raw, file_name, ext
						);

						upload_files.insert(
							format!("maven/{}", get_path_from_artifact(&path)?),
							crate::utils::UploadFile {
								file: extract_file.clone(),
								content_type: None,
							},
						);

						let mut lib = interfrost::api::minecraft::Library {
							downloads: None,
							extract: None,
							name: path.clone(),
							url: Some(crate::utils::format_url("maven/")),
							natives: None,
							rules: None,
							checksums: None,
							include_in_classpath: false,
							downloadable: true,
						};
						crate::utils::pin_uploaded(&mut lib, extract_file).await?;
						libs.push(lib);

						Ok(format!("[{path}]"))
					}

					let client = if entry.client.starts_with('/') {
						extract_data(
							&mut zip,
							&key,
							&entry.client,
							upload_files,
							&mut version_info.libraries,
							mod_loader,
							loader,
						)
						.await?
					} else {
						entry.client.clone()
					};

					let server = if entry.server.starts_with('/') {
						extract_data(
							&mut zip,
							&key,
							&entry.server,
							upload_files,
							&mut version_info.libraries,
							mod_loader,
							loader,
						)
						.await?
					} else {
						entry.server.clone()
					};

					new_data.insert(
						key.clone(),
						interfrost::api::modded::SidedDataEntry { client, server },
					);
				}

				version_info.data = Some(new_data);

				Ok(version_info)
			} else {
				Err(crate::utils::ErrorKind::InvalidInput(format!(
					"Unknown format version {} for loader {}",
					loader.format_version, loader.installer_url
				))
				.into())
			}
		}

		let semaphore = &semaphore;
		let hashes = &crate::utils::LibraryHashes::new();
		let results = futures::future::join_all(fetch_versions.iter().map(|&loader| async move {
			let raw = crate::utils::download_file(&loader.installer_url, None, semaphore).await?;

			read_forge_installer(
				raw,
				loader,
				maven_url,
				mod_loader,
				hashes,
				semaphore,
				upload_files,
				mirror_artifacts,
			)
			.await
		}))
		.await;

		let mut failed = Vec::new();
		let mut fetched = HashSet::new();
		for (loader, result) in fetch_versions.iter().zip(results) {
			let version_info = match result {
				Ok(version_info) => version_info,
				Err(err) if err.is_not_found() => {
					tracing::warn!("skipping {}: installer not found", loader.raw);
					continue;
				}
				Err(err) => {
					tracing::error!("skipping {}: {err:?}", loader.raw);
					failed.push(&*loader.raw);
					continue;
				}
			};

			upload_files.insert(
				format!(
					"{mod_loader}/v{format_version}/versions/{}.json",
					loader.loader_version
				),
				crate::utils::UploadFile {
					file: Bytes::from(serde_json::to_vec(&version_info)?),
					content_type: Some("application/json".to_string()),
				},
			);

			fetched.insert(&*loader.raw);
		}

		let forge_manifest_path = format!("{mod_loader}/v{format_version}/manifest.json",);

		let manifest = interfrost::api::modded::Manifest {
			game_versions: forge_versions
				.iter()
				.filter(|x| fetched.contains(&*x.raw) || in_manifest(x))
				.sorted_by(|a, b| b.game_version.cmp(&a.game_version))
				.rev()
				.chunk_by(|x| x.game_version.clone())
				.into_iter()
				.map(|(game_version, loaders)| interfrost::api::modded::Version {
					id: game_version,
					stable: true,
					loaders: loaders
						.map(|x| interfrost::api::modded::LoaderVersion {
							url: crate::utils::format_url(&format!(
								"{mod_loader}/v{format_version}/versions/{}.json",
								x.loader_version
							)),
							id: x.loader_version.clone(),
							stable: false,
						})
						.collect(),
				})
				.collect(),
			libraries_pinned: unpinned.len() <= REPINS_PER_RUN
				&& repins.iter().all(|x| fetched.contains(&*x.raw)),
		};

		upload_files.insert(
			forge_manifest_path,
			crate::utils::UploadFile {
				file: Bytes::from(serde_json::to_vec(&manifest)?),
				content_type: Some("application/json".to_string()),
			},
		);

		if !failed.is_empty() {
			return Err(crate::utils::ErrorKind::InvalidInput(format!(
				"failed to fetch {mod_loader} versions: {}",
				failed.join(", ")
			))
			.into());
		}
	}

	Ok(())
}

const BLACKLIST_AFTER: usize = 5;
/// Rebuilding a profile re-downloads its installer and keeps the extracted files in memory until
/// the upload, so published profiles are repinned a few at a time.
const REPINS_PER_RUN: usize = 10;

/// Published versions whose profile still waits for pinning. Rebuilding a profile also mirrors its
/// libraries, so one version for every jar missing from our maven comes first, then the versions with
/// broken natives, then the oldest.
async fn find_unpinned<'a>(
	versions: &'a [ForgeVersion],
	in_manifest: impl Fn(&ForgeVersion) -> bool,
	mod_loader: &str,
	format_version: usize,
	semaphore: &Arc<Semaphore>,
) -> Vec<&'a ForgeVersion> {
	let published = versions.iter().filter(|x| in_manifest(x));
	let unpinned = futures::future::join_all(published.map(|version| async move {
		let profile = crate::utils::fetch_json::<PartialVersionInfo>(
			&crate::utils::format_url(&format!(
				"{mod_loader}/v{format_version}/versions/{}.json",
				version.loader_version
			)),
			semaphore,
		)
		.await
		.ok()?;
		let broken_natives = profile
			.libraries
			.iter()
			.any(crate::utils::is_unpinned_native);
		let libraries = profile
			.libraries
			.into_iter()
			.filter(crate::utils::awaits_pinning)
			.map(|x| x.name)
			.collect::<Vec<_>>();

		(broken_natives || !libraries.is_empty()).then_some((version, libraries, broken_natives))
	}))
	.await
	.into_iter()
	.flatten()
	.collect::<Vec<_>>();

	let libraries = unpinned.iter().flat_map(|(_, x, _)| x).unique();
	let missing = futures::future::join_all(libraries.map(|name| async move {
		crate::utils::is_missing_from_maven(name, semaphore)
			.await
			.then(|| name.clone())
	}))
	.await
	.into_iter()
	.flatten()
	.collect::<HashSet<_>>();
	tracing::info!(
		"{} {mod_loader} profiles await pinning, {} of their libraries are missing from our maven",
		unpinned.len(),
		missing.len()
	);

	missing_first(unpinned, missing)
}

fn missing_first(
	unpinned: Vec<(&ForgeVersion, Vec<String>, bool)>,
	mut missing: HashSet<String>,
) -> Vec<&ForgeVersion> {
	let (first, mut rest) = unpinned
		.into_iter()
		.partition::<Vec<_>, _>(|(_, libraries, _)| {
			libraries.iter().filter(|&x| missing.remove(x)).count() > 0
		});
	rest.sort_by_key(|&(_, _, broken_natives)| !broken_natives);

	first
		.into_iter()
		.chain(rest)
		.map(|(version, ..)| version)
		.collect()
}

fn versions_to_fetch(
	versions: &[ForgeVersion],
	in_manifest: impl Fn(&ForgeVersion) -> bool,
) -> Vec<&ForgeVersion> {
	versions
		.iter()
		.enumerate()
		.filter(|(_, version)| !in_manifest(version))
		.filter(|&(index, version)| {
			let newer = versions[index + 1..]
				.iter()
				.filter(|x| x.game_version == version.game_version && in_manifest(x))
				.count();

			if newer >= BLACKLIST_AFTER {
				tracing::debug!(
					"{} is blacklisted, {newer} newer versions exist",
					version.raw
				);
			}

			newer < BLACKLIST_AFTER
		})
		.map(|(_, version)| version)
		.collect()
}

#[derive(Debug)]
struct ForgeVersion {
	pub format_version: usize,
	pub raw: String,
	pub loader_version: String,
	pub game_version: String,
	pub installer_url: String,
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn missing_jars_come_first_then_broken_natives() {
		let versions = ["1", "2", "3", "4", "5"].map(|loader_version| ForgeVersion {
			format_version: 1,
			raw: loader_version.to_string(),
			loader_version: loader_version.to_string(),
			game_version: "1.7.10".to_string(),
			installer_url: String::new(),
		});
		let libraries: [&[&str]; 5] = [
			&["present"],
			&["present", "netty", "lang3"],
			&["netty"],
			&["lang3", "asm"],
			&["asm"],
		];
		let unpinned = versions
			.iter()
			.zip(libraries)
			.map(|(version, x)| {
				let libraries = x.iter().map(ToString::to_string).collect();
				(version, libraries, version.loader_version == "3")
			})
			.collect();
		let missing = ["netty", "lang3", "asm"].map(String::from).into();

		let order = missing_first(unpinned, missing)
			.into_iter()
			.map(|x| &*x.loader_version)
			.collect::<Vec<_>>();

		assert_eq!(order, ["2", "4", "3", "1", "5"]);
	}
}

use crate::utils::prelude::*;
use itertools::Itertools;
use std::collections::BTreeSet;
use tracing_error::ErrorLayer;
use tracing_subscriber::prelude::*;
use tracing_subscriber::{EnvFilter, fmt};

mod api;
pub mod utils;

pub type UploadFiles = DashMap<String, utils::UploadFile>;
pub type MirrorArtifacts = DashMap<String, utils::MirrorArtifact>;

#[tokio::main]
async fn main() -> utils::Result<()> {
	dotenvy::dotenv().ok();

	let subscriber = tracing_subscriber::registry()
		.with(fmt::layer())
		.with(EnvFilter::from_default_env())
		.with(ErrorLayer::default());

	tracing::subscriber::set_global_default(subscriber)?;
	tracing::info!("initialized core metadata tasks. starting!");

	if utils::check_env_vars() {
		tracing::error!(
			"some environment variables are missing! please check your environment and re run"
		);
		return Ok(());
	}

	tracing::info!("starting semaphore");
	let semaphore = Arc::new(Semaphore::new(
		dotenvy::var("CONCURRENCY_LIMIT")
			.ok()
			.and_then(|x| x.parse().ok())
			.unwrap_or(10),
	));

	let final_upload_files: UploadFiles = DashMap::new();

	let mut sources = Vec::new();
	let mut failed = BTreeSet::new();

	macro_rules! fetch {
		($source:literal, |$upload_files:ident, $mirror_artifacts:ident| $call:expr) => {
			let (upload_files, mirror_artifacts) = (UploadFiles::new(), MirrorArtifacts::new());
			let ($upload_files, $mirror_artifacts) = (&upload_files, &mirror_artifacts);
			if let Err(err) = $call.await {
				tracing::error!("failed to fetch {} metadata: {err:?}", $source);
				failed.insert($source);
			}
			sources.push(($source, upload_files, mirror_artifacts));
		};
	}

	fetch!("minecraft", |upload_files, mirror_artifacts| {
		api::minecraft::fetch(
			semaphore.clone(),
			upload_files,
			&final_upload_files,
			mirror_artifacts,
		)
	});
	fetch!("fabric", |upload_files, mirror_artifacts| {
		api::fabric::fetch_fabric(semaphore.clone(), upload_files, mirror_artifacts)
	});
	fetch!("quilt", |upload_files, mirror_artifacts| {
		api::fabric::fetch_quilt(semaphore.clone(), upload_files, mirror_artifacts)
	});
	fetch!("ornithe", |upload_files, mirror_artifacts| {
		api::ornithe::fetch(semaphore.clone(), upload_files, mirror_artifacts)
	});
	fetch!("neoforge", |upload_files, mirror_artifacts| {
		api::forge::fetch_neo(semaphore.clone(), upload_files, mirror_artifacts)
	});
	fetch!("forge", |upload_files, mirror_artifacts| {
		api::forge::fetch_forge(semaphore.clone(), upload_files, mirror_artifacts)
	});

	// each source is published on its own, so a dead mirror only holds back the loader that needs it
	for (source, upload_files, mirror_artifacts) in &sources {
		tracing::info!("uploading {source} to bucket");
		let mut result = publish(upload_files, mirror_artifacts, &semaphore).await;
		if result.is_ok() && *source == "minecraft" {
			result = upload_all(&final_upload_files, |_| true, &semaphore).await;
		}
		if let Err(err) = result {
			tracing::error!("failed to publish {source}: {err:?}");
			failed.insert(*source);
		}
	}

	tracing::info!("clearing cloudflare cache on updated artifacts");
	if dotenvy::var("CLOUDFLARE_INTEGRATION")
		.ok()
		.and_then(|x| x.parse::<bool>().ok())
		.unwrap_or(false)
	{
		if let Ok(token) = dotenvy::var("CLOUDFLARE_TOKEN") {
			if let Ok(zone_id) = dotenvy::var("CLOUDFLARE_ZONE_ID") {
				// a source that failed halfway still wrote some of its files, so purge everything
				let cache_clears = sources
					.into_iter()
					.flat_map(|(_, upload_files, mirror_artifacts)| {
						upload_files.into_iter().map(|x| x.0).chain(
							mirror_artifacts
								.into_iter()
								.map(|x| format!("maven/{}", x.0)),
						)
					})
					.chain(final_upload_files.into_iter().map(|x| x.0))
					.unique()
					.map(|x| utils::format_url(&x))
					.collect::<Vec<_>>();

				tracing::info!("clearing cloudflare chunks");
				for chunk in cache_clears.chunks(100) {
					for attempt in 1..=5u64 {
						let res = utils::REQWEST_CLIENT
							.post(format!(
								"https://api.cloudflare.com/client/v4/zones/{zone_id}/purge_cache"
							))
							.bearer_auth(&token)
							.json(&serde_json::json!({
								"files": chunk
							}))
							.send()
							.await
							.and_then(|res| {
								if res.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
									Ok(Some(res))
								} else {
									res.error_for_status().map(|_| None)
								}
							});

						match res {
							Ok(Some(res)) if attempt < 5 => {
								let wait = res
									.headers()
									.get(reqwest::header::RETRY_AFTER)
									.and_then(|x| x.to_str().ok())
									.and_then(|x| x.parse::<u64>().ok())
									.unwrap_or(30 * attempt)
									.min(300);
								tracing::warn!(
									"cloudflare purge rate limited, retrying in {wait}s (attempt {attempt})"
								);
								tokio::time::sleep(std::time::Duration::from_secs(wait)).await;
							}
							Ok(Some(_)) => {
								tracing::warn!(
									"cloudflare purge still rate limited, skipping chunk"
								);
								break;
							}
							Ok(None) => break,
							Err(err) => {
								tracing::warn!("cloudflare purge failed, skipping chunk: {err}");
								break;
							}
						}
					}
				}
			}
		}
	}

	if !failed.is_empty() {
		return Err(utils::ErrorKind::InvalidInput(format!(
			"published what worked, but these sources failed: {}",
			failed.iter().join(", ")
		))
		.as_error());
	}

	Ok(())
}

/// Uploads jars, then profiles, then the manifest and other indexes. Later runs trust an index over
/// the profiles it lists, and a profile over the jars it lists, so neither may go up first.
async fn publish(
	upload_files: &UploadFiles,
	mirror_artifacts: &MirrorArtifacts,
	semaphore: &Arc<Semaphore>,
) -> utils::Result<()> {
	let is_jar = |path: &str| path.starts_with("maven/");
	let is_profile = |path: &str| !is_jar(path) && path.contains("/versions/");
	upload_all(upload_files, is_jar, semaphore).await?;

	futures::future::try_join_all(mirror_artifacts.iter().map(|x| {
		utils::upload_url_to_bucket_mirrors(
			format!("maven/{}", x.key()),
			x.value()
				.mirrors
				.iter()
				.map(|mirror| {
					if mirror.entire_url {
						mirror.path.clone()
					} else {
						format!("{}{}", mirror.path, x.key())
					}
				})
				.collect(),
			x.sha1.clone(),
			semaphore,
		)
	}))
	.await?;

	upload_all(upload_files, is_profile, semaphore).await?;
	upload_all(upload_files, |x| !is_jar(x) && !is_profile(x), semaphore).await
}

async fn upload_all(
	files: &UploadFiles,
	filter: impl Fn(&str) -> bool,
	semaphore: &Arc<Semaphore>,
) -> utils::Result<()> {
	futures::future::try_join_all(files.iter().filter(|x| filter(x.key())).map(|x| {
		utils::upload_file_to_bucket(
			x.key().clone(),
			x.value().file.clone(),
			x.value().content_type.clone(),
			semaphore,
		)
	}))
	.await?;
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::io::{Read, Write};
	use std::sync::Mutex;

	#[tokio::test]
	async fn jars_then_profiles_then_indexes_are_published() {
		let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
		let url = format!("http://{}", listener.local_addr().unwrap());
		for (key, value) in [
			("S3_URL", &*url),
			("S3_REGION", "path-style"),
			("S3_BUCKET_NAME", "test"),
			("S3_ACCESS_TOKEN", "test"),
			("S3_SECRET", "test"),
		] {
			unsafe { std::env::set_var(key, value) };
		}

		let uploads = Arc::new(Mutex::new(Vec::new()));
		let seen = uploads.clone();
		std::thread::spawn(move || {
			for stream in listener.incoming() {
				let mut stream = stream.unwrap();
				let mut request = Vec::new();
				let mut buffer = [0; 4096];
				while !request.ends_with(b"\r\n\r\nbody") {
					let read = stream.read(&mut buffer).unwrap();
					assert_ne!(read, 0);
					request.extend_from_slice(&buffer[..read]);
				}
				let request = String::from_utf8(request).unwrap();
				let path = request.split(' ').nth(1).unwrap().to_string();
				let status = if path.contains("broken") {
					"403 Forbidden"
				} else {
					"200 OK"
				};
				seen.lock().unwrap().push(path);
				stream
					.write_all(
						format!(
							"HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
						)
						.as_bytes(),
					)
					.unwrap();
			}
		});

		let semaphore = Arc::new(Semaphore::new(1));
		let upload_files = UploadFiles::new();
		let insert = |path: &str| {
			upload_files.insert(
				path.to_string(),
				utils::UploadFile {
					file: Bytes::from_static(b"body"),
					content_type: None,
				},
			);
		};
		insert("forge/v0/manifest.json");
		insert("forge/v0/versions/1.json");
		insert("maven/a.jar");
		let dead = MirrorArtifacts::new();
		utils::insert_mirrored_artifact(
			"a:b:1",
			None,
			vec!["https://127.0.0.1:1/".to_string()],
			false,
			&dead,
		)
		.unwrap();

		assert!(publish(&upload_files, &dead, &semaphore).await.is_err());
		assert_eq!(*uploads.lock().unwrap(), ["/test/maven/a.jar"]);

		uploads.lock().unwrap().clear();
		publish(&upload_files, &MirrorArtifacts::new(), &semaphore)
			.await
			.unwrap();
		assert_eq!(
			*uploads.lock().unwrap(),
			[
				"/test/maven/a.jar",
				"/test/forge/v0/versions/1.json",
				"/test/forge/v0/manifest.json"
			]
		);

		uploads.lock().unwrap().clear();
		insert("forge/v0/versions/broken.json");
		assert!(
			publish(&upload_files, &MirrorArtifacts::new(), &semaphore)
				.await
				.is_err()
		);
		let uploads = uploads.lock().unwrap();
		assert!(uploads.iter().any(|x| x.contains("broken")));
		assert!(!uploads.iter().any(|x| x.contains("manifest")));
	}
}

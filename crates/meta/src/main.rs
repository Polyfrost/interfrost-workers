use crate::utils::prelude::*;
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

	let upload_files: UploadFiles = DashMap::new();
	let final_upload_files: UploadFiles = DashMap::new();
	let mirror_artifacts: MirrorArtifacts = DashMap::new();

	let mut failed = Vec::new();

	macro_rules! fetch {
		($source:literal, $call:expr) => {
			if let Err(err) = $call.await {
				tracing::error!("failed to fetch {} metadata: {err:?}", $source);
				failed.push($source);
			}
		};
	}

	fetch!(
		"minecraft",
		api::minecraft::fetch(
			semaphore.clone(),
			&upload_files,
			&final_upload_files,
			&mirror_artifacts,
		)
	);
	fetch!(
		"fabric",
		api::fabric::fetch_fabric(semaphore.clone(), &upload_files, &mirror_artifacts)
	);
	fetch!(
		"quilt",
		api::fabric::fetch_quilt(semaphore.clone(), &upload_files, &mirror_artifacts)
	);
	fetch!(
		"ornithe",
		api::ornithe::fetch(semaphore.clone(), &upload_files, &mirror_artifacts)
	);
	fetch!(
		"neoforge",
		api::forge::fetch_neo(semaphore.clone(), &upload_files, &mirror_artifacts)
	);
	fetch!(
		"forge",
		api::forge::fetch_forge(semaphore.clone(), &upload_files, &mirror_artifacts)
	);

	// published loader profiles aren't checked for missing jars again, so every jar has to be up
	// before them. Minecraft needs none of the jars, so a dead mirror doesn't hold it back.
	let is_minecraft = |path: &str| path.starts_with("minecraft/");
	let is_jar = |path: &str| path.starts_with("maven/");

	tracing::info!("uploading minecraft metadata and extracted artifacts to bucket");
	upload_all(&upload_files, |x| is_minecraft(x) || is_jar(x), &semaphore).await?;

	tracing::info!("uploading mirrored artifacts to bucket");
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
			&semaphore,
		)
	}))
	.await?;

	tracing::info!("uploading loader metadata to bucket");
	upload_all(
		&upload_files,
		|x| !is_minecraft(x) && !is_jar(x),
		&semaphore,
	)
	.await?;

	upload_all(&final_upload_files, |_| true, &semaphore).await?;

	tracing::info!("clearing cloudflare cache on updated artifacts");
	if dotenvy::var("CLOUDFLARE_INTEGRATION")
		.ok()
		.and_then(|x| x.parse::<bool>().ok())
		.unwrap_or(false)
	{
		if let Ok(token) = dotenvy::var("CLOUDFLARE_TOKEN") {
			if let Ok(zone_id) = dotenvy::var("CLOUDFLARE_ZONE_ID") {
				let cache_clears = upload_files
					.into_iter()
					.chain(final_upload_files)
					.map(|x| utils::format_url(&x.0))
					.chain(
						mirror_artifacts
							.into_iter()
							.map(|x| utils::format_url(&format!("maven/{}", x.0))),
					)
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
								tracing::warn!("cloudflare purge still rate limited, skipping chunk");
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
			"published what was fetched, but these sources failed: {}",
			failed.join(", ")
		))
		.as_error());
	}

	Ok(())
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

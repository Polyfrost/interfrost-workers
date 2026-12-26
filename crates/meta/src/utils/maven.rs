use crate::utils::prelude::*;
use interfrost::api::minecraft::{Library, LibraryDownload, LibraryDownloads};
use interfrost::utils::get_path_from_artifact;
use s3::creds::Credentials;
use s3::{Bucket, Region};

static BUCKET: std::sync::LazyLock<Bucket> = std::sync::LazyLock::new(|| {
	let region = dotenvy::var("S3_REGION").unwrap();
	let b = Bucket::new(
		&dotenvy::var("S3_BUCKET_NAME").unwrap(),
		if &*region == "r2" {
			Region::R2 {
				account_id: dotenvy::var("S3_URL").unwrap(),
			}
		} else {
			Region::Custom {
				region: region.clone(),
				endpoint: dotenvy::var("S3_URL").unwrap(),
			}
		},
		Credentials::new(
			Some(&*dotenvy::var("S3_ACCESS_TOKEN").unwrap()),
			Some(&*dotenvy::var("S3_SECRET").unwrap()),
			None,
			None,
			None,
		)
		.unwrap(),
	)
	.unwrap();

	if region == "path-style" {
		*b.with_path_style()
	} else {
		*b
	}
});

pub static REQWEST_CLIENT: std::sync::LazyLock<reqwest::Client> = std::sync::LazyLock::new(|| {
	let mut headers = reqwest::header::HeaderMap::new();
	if let Ok(header) = reqwest::header::HeaderValue::from_str(&format!(
		"pulseflow/workers/{} (help@worker.dyn.gay)",
		env!("CARGO_PKG_VERSION")
	)) {
		headers.insert(reqwest::header::USER_AGENT, header);
	}

	reqwest::Client::builder()
		.tcp_keepalive(Some(std::time::Duration::from_secs(15)))
		.timeout(std::time::Duration::from_secs(30))
		.default_headers(headers)
		.build()
		.unwrap()
});

#[tracing::instrument(skip(bytes, semaphore))]
pub async fn upload_file_to_bucket(
	path: String,
	bytes: Bytes,
	content_type: Option<String>,
	semaphore: &Arc<Semaphore>,
) -> crate::utils::Result<()> {
	const RETRIES: i32 = 3;
	let _permit = semaphore.acquire().await?;
	let key = path.clone();

	for attempt in 1..=(RETRIES + 1) {
		tracing::trace!("attempting file upload, attempt {attempt}");
		let result = if let Some(ref content_type) = content_type {
			BUCKET
				.put_object_with_content_type(key.clone(), &bytes, content_type)
				.await
		} else {
			BUCKET.put_object(key.clone(), &bytes).await
		}
		.map_err(|err| crate::utils::ErrorKind::S3 {
			inner: Box::new(err),
			file: path.clone(),
		});

		match result {
			Ok(_) => return Ok(()),
			Err(_) if attempt <= RETRIES => continue,
			Err(_) => {
				result?;
			}
		}
	}
	unreachable!()
}

pub async fn upload_url_to_bucket_mirrors(
	upload_path: String,
	mirrors: Vec<String>,
	sha1: Option<String>,
	semaphore: &Arc<Semaphore>,
) -> crate::utils::Result<()> {
	if mirrors.is_empty() {
		return Err(
			crate::utils::ErrorKind::InvalidInput("no mirrors provided!".to_string()).into(),
		);
	}

	for (index, mirror) in mirrors.iter().enumerate() {
		let result =
			upload_url_to_bucket(upload_path.clone(), mirror.clone(), sha1.clone(), semaphore)
				.await;

		if result.is_ok() || (result.is_err() && index == (mirrors.len() - 1)) {
			return result;
		}
	}

	unreachable!()
}

#[tracing::instrument(skip(semaphore))]
pub async fn upload_url_to_bucket(
	path: String,
	url: String,
	sha1: Option<String>,
	semaphore: &Arc<Semaphore>,
) -> crate::utils::Result<()> {
	let data = download_file(&url, sha1.as_deref(), semaphore).await?;
	upload_file_to_bucket(path, data, None, semaphore).await?;

	Ok(())
}

#[tracing::instrument(skip(bytes))]
pub async fn sha1_async(bytes: Bytes) -> crate::utils::Result<String> {
	Ok(tokio::task::spawn_blocking(move || sha1_smol::Sha1::from(bytes).hexdigest()).await?)
}

#[tracing::instrument(skip(semaphore))]
pub async fn download_file(
	url: &str,
	sha1: Option<&str>,
	semaphore: &Arc<Semaphore>,
) -> crate::utils::Result<Bytes> {
	const RETRIES: u32 = 10;
	let _permit = semaphore.acquire().await?;
	tracing::trace!("starting file download!");

	for attempt in 1..=(RETRIES + 1) {
		let result = REQWEST_CLIENT
			.get(url.replace("http://", "https://"))
			.send()
			.await
			.and_then(reqwest::Response::error_for_status);

		match result {
			Ok(x) => {
				let bytes = x.bytes().await;

				if let Ok(bytes) = bytes {
					if let Some(sha1) = sha1 {
						if &*sha1_async(bytes.clone()).await? != sha1 {
							if attempt <= 3 {
								continue;
							}
							return Err(crate::utils::ErrorKind::ChecksumFailure {
								hash: sha1.to_string(),
								url: url.to_string(),
								tries: attempt,
							}
							.into());
						}
					}

					return Ok(bytes);
				} else if attempt <= RETRIES {
					continue;
				} else if let Err(err) = bytes {
					return Err(crate::utils::ErrorKind::Fetch {
						inner: err,
						item: url.to_string(),
					}
					.into());
				}
			}
			Err(err)
				if attempt <= RETRIES && err.status() != Some(reqwest::StatusCode::NOT_FOUND) => {}
			Err(err) => {
				return Err(crate::utils::ErrorKind::Fetch {
					inner: err,
					item: url.to_string(),
				}
				.into());
			}
		}
	}

	unreachable!()
}

pub async fn fetch_json<T: DeserializeOwned>(
	url: &str,
	semaphore: &Arc<Semaphore>,
) -> crate::utils::Result<T> {
	Ok(serde_json::from_slice(
		&download_file(url, None, semaphore).await?,
	)?)
}

pub async fn fetch_xml<T: DeserializeOwned>(
	url: &str,
	semaphore: &Arc<Semaphore>,
) -> crate::utils::Result<T> {
	Ok(serde_xml_rs::from_reader(
		&*download_file(url, None, semaphore).await?,
	)?)
}

#[must_use]
pub fn format_url(path: &str) -> String {
	format!("{}/{}", &*dotenvy::var("BASE_URL").unwrap(), path)
}

pub type LibraryHashes = DashMap<String, Arc<tokio::sync::OnceCell<Option<(String, u32)>>>>;

#[must_use]
pub fn is_unpinned(library: &Library) -> bool {
	library.downloadable && library.downloads.is_none()
}

pub async fn pin_library(
	library: &mut Library,
	fallback_maven: &str,
	hashes: &LibraryHashes,
	semaphore: &Arc<Semaphore>,
	mirror_artifacts: &crate::MirrorArtifacts,
) -> crate::utils::Result<()> {
	let source = library
		.url
		.clone()
		.unwrap_or_else(|| fallback_maven.to_string());
	pin_library_from(library, vec![source], hashes, semaphore, mirror_artifacts).await
}

pub async fn pin_library_from(
	library: &mut Library,
	sources: Vec<String>,
	hashes: &LibraryHashes,
	semaphore: &Arc<Semaphore>,
	mirror_artifacts: &crate::MirrorArtifacts,
) -> crate::utils::Result<()> {
	if !is_unpinned(library) {
		return Ok(());
	}

	if library.natives.is_some() || library.extract.is_some() {
		crate::utils::insert_mirrored_artifact(
			&library.name,
			None,
			sources,
			false,
			mirror_artifacts,
		)?;
		library.url = Some(format_url("maven/"));
		return Ok(());
	}

	let cell = hashes.entry(library.name.clone()).or_default().clone();
	let pinned = cell
		.get_or_init(|| async {
			let path = get_path_from_artifact(&library.name).ok()?;
			for source in &sources {
				match download_file(&format!("{source}{path}"), None, semaphore).await {
					Ok(bytes) => match hash(&library.name, bytes).await {
						Ok(pinned) => return Some(pinned),
						Err(err) => {
							tracing::warn!("leaving {} unpinned: {err:?}", library.name);
							return None;
						}
					},
					Err(err) => {
						tracing::warn!("couldn't hash {} from {source}: {err:?}", library.name);
					}
				}
			}
			tracing::warn!("leaving {} unpinned, no source served it", library.name);
			None
		})
		.await
		.clone();

	// a library nothing serves keeps its own url and isn't mirrored, since a failed mirror
	// upload fails the whole run
	let Some((sha1, size)) = pinned else {
		return Ok(());
	};

	crate::utils::insert_mirrored_artifact(
		&library.name,
		Some(sha1.clone()),
		sources,
		false,
		mirror_artifacts,
	)?;
	set_downloads(library, sha1, size)
}

/// Whether a published profile still has a library an older worker mirrored to our maven without
/// a sha1 and size. Libraries no source served keep their own url, so they don't count.
#[must_use]
pub fn awaits_pinning(library: &Library) -> bool {
	is_unpinned(library)
		&& library.natives.is_none()
		&& library.extract.is_none()
		&& library.url.as_deref() == Some(&*format_url("maven/"))
}

/// Whether a published profile lists a native without its classifiers. Launchers then ask for a
/// plain jar, which natives don't have.
#[must_use]
pub fn is_unpinned_native(library: &Library) -> bool {
	is_unpinned(library) && (library.natives.is_some() || library.extract.is_some())
}

/// Only a 404 counts as missing, so an outage doesn't mark every library.
pub async fn is_missing_from_maven(name: &str, semaphore: &Arc<Semaphore>) -> bool {
	let Ok(path) = get_path_from_artifact(name) else {
		return false;
	};
	let Ok(_permit) = semaphore.acquire().await else {
		return false;
	};

	REQWEST_CLIENT
		.head(format_url(&format!("maven/{path}")))
		.send()
		.await
		.is_ok_and(|x| x.status() == reqwest::StatusCode::NOT_FOUND)
}

pub async fn pin_uploaded(library: &mut Library, bytes: Bytes) -> crate::utils::Result<()> {
	if !is_unpinned(library) {
		return Ok(());
	}

	let (sha1, size) = hash(&library.name, bytes).await?;
	set_downloads(library, sha1, size)
}

async fn hash(name: &str, bytes: Bytes) -> crate::utils::Result<(String, u32)> {
	let size = u32::try_from(bytes.len())
		.map_err(|_| crate::utils::ErrorKind::InvalidInput(format!("{name} is too large")))?;
	Ok((sha1_async(bytes).await?, size))
}

fn set_downloads(library: &mut Library, sha1: String, size: u32) -> crate::utils::Result<()> {
	let path = get_path_from_artifact(&library.name)?;
	library.url = Some(format_url("maven/"));
	library.downloads = Some(LibraryDownloads {
		artifact: Some(LibraryDownload {
			url: format_url(&format!("maven/{path}")),
			path: Some(path),
			sha1,
			size,
		}),
		classifiers: None,
	});

	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;

	#[tokio::test]
	async fn a_pinned_library_points_at_our_maven_with_its_hash() {
		unsafe { std::env::set_var("BASE_URL", "https://meta.example") };
		let mirror_artifacts = crate::MirrorArtifacts::new();
		let mut library = serde_json::from_str::<Library>(
			r#"{ "name": "net.fabricmc:fabric-loader:0.20.1", "url": "https://maven.fabricmc.net/" }"#,
		)
		.unwrap();
		assert!(is_unpinned(&library));

		let hashes = LibraryHashes::new();
		hashes.insert(
			library.name.clone(),
			Arc::new(tokio::sync::OnceCell::new_with(Some(Some((
				"abc".to_string(),
				42,
			))))),
		);
		pin_library_from(
			&mut library,
			vec![
				"https://maven.fabricmc.net/".to_string(),
				"https://maven.creeperhost.net/".to_string(),
			],
			&hashes,
			&Arc::new(Semaphore::new(1)),
			&mirror_artifacts,
		)
		.await
		.unwrap();

		assert!(!is_unpinned(&library));
		let artifact = library.downloads.unwrap().artifact.unwrap();
		assert_eq!(artifact.sha1, "abc");
		assert_eq!(artifact.size, 42);
		assert_eq!(
			artifact.url,
			"https://meta.example/maven/net/fabricmc/fabric-loader/0.20.1/fabric-loader-0.20.1.jar"
		);
		assert_eq!(library.url.as_deref(), Some("https://meta.example/maven/"));

		let mirror = mirror_artifacts
			.get("net/fabricmc/fabric-loader/0.20.1/fabric-loader-0.20.1.jar")
			.unwrap();
		assert_eq!(mirror.sha1.as_deref(), Some("abc"));
		assert!(mirror.mirrors.contains(&crate::utils::Mirror {
			path: "https://maven.fabricmc.net/".to_string(),
			entire_url: false,
		}));
		assert_eq!(mirror.mirrors.len(), 2);
	}

	#[tokio::test]
	async fn an_uploaded_library_is_pinned_to_its_bytes() {
		unsafe { std::env::set_var("BASE_URL", "https://meta.example") };
		let mut library = serde_json::from_str::<Library>(
			r#"{ "name": "net.minecraftforge:forge:1.8.9-11.15.1.2318-1.8.9" }"#,
		)
		.unwrap();

		pin_uploaded(&mut library, Bytes::from_static(b"forge"))
			.await
			.unwrap();

		let artifact = library.downloads.unwrap().artifact.unwrap();
		assert_eq!(artifact.sha1, "52b7362eed5e398bad39dafb5ad68515e6547a3a");
		assert_eq!(artifact.size, 5);
	}

	#[tokio::test]
	async fn a_library_nothing_serves_keeps_its_url_and_is_not_mirrored() {
		unsafe { std::env::set_var("BASE_URL", "https://meta.example") };
		let mirror_artifacts = crate::MirrorArtifacts::new();
		let mut library = serde_json::from_str::<Library>(
			r#"{ "name": "org.scala-lang:scala-library:2.11.1", "url": "https://files.minecraftforge.net/maven/" }"#,
		)
		.unwrap();
		let hashes = LibraryHashes::new();
		hashes.insert(
			library.name.clone(),
			Arc::new(tokio::sync::OnceCell::new_with(Some(None))),
		);

		pin_library_from(
			&mut library,
			vec!["https://files.minecraftforge.net/maven/".to_string()],
			&hashes,
			&Arc::new(Semaphore::new(1)),
			&mirror_artifacts,
		)
		.await
		.unwrap();

		assert!(mirror_artifacts.is_empty());
		assert_eq!(
			library.url.as_deref(),
			Some("https://files.minecraftforge.net/maven/")
		);
		assert!(is_unpinned(&library) && !awaits_pinning(&library));
		library.url = Some(format_url("maven/"));
		assert!(awaits_pinning(&library));
	}
}

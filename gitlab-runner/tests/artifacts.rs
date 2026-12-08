use std::borrow::Cow;
use std::io::{Cursor, Read, Write};

use flate2::read::GzDecoder;
use tracing::instrument::WithSubscriber;
use tracing_subscriber::Registry;
use tracing_subscriber::layer::SubscriberExt;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use gitlab_runner::job::{Job, MAX_IN_MEMORY_ARTIFACT_SIZE};
use gitlab_runner::{GitlabLayer, JobHandler, JobResult, Phase, RunnerBuilder, UploadableFile};
use gitlab_runner_mock::{
    GitlabRunnerMock, MockJobArtifactWhen, MockJobState, MockJobStepName, MockJobStepWhen,
};

#[derive(PartialEq, Eq)]
enum TestFile {
    Test,
    Test2,
    TestDir,
}

#[async_trait::async_trait]
impl UploadableFile for TestFile {
    type Data<'a> = &'a [u8];

    fn get_path(&self) -> Cow<'_, str> {
        match self {
            TestFile::Test => "test".into(),
            TestFile::Test2 => "./test2".into(),
            TestFile::TestDir => "dir/test".into(),
        }
    }
    async fn get_data(&self) -> Result<&'_ [u8], ()> {
        Ok(match self {
            TestFile::Test => b"testdata".as_slice(),
            TestFile::Test2 => b"testdata2".as_slice(),
            TestFile::TestDir => b"testdata-dir".as_slice(),
        })
    }
}

struct Upload();

#[async_trait::async_trait]
impl JobHandler<TestFile> for Upload {
    async fn step(&mut self, _script: &[String], _phase: Phase) -> JobResult {
        Ok(())
    }

    async fn get_uploadable_files(
        &mut self,
    ) -> Result<Box<dyn Iterator<Item = TestFile> + Send>, ()> {
        Ok(Box::new(
            [TestFile::Test, TestFile::Test2, TestFile::TestDir].into_iter(),
        ))
    }
}

struct Download();

impl Download {
    async fn new(job: Job) -> Self {
        assert_eq!(job.dependencies().count(), 1);
        for d in job.dependencies() {
            let mut artifact = d
                .download()
                .await
                .unwrap()
                .expect("No artifacts to download");
            let mut names: Vec<_> = artifact
                .file_names()
                .collect::<std::io::Result<Vec<_>>>()
                .expect("Failed to get artifact file names");
            names.sort_unstable();
            assert_eq!(3, names.len());
            assert_eq!(&["dir/test", "test", "test2"], names.as_slice());

            for (name, expected) in [
                ("test", "testdata"),
                ("test2", "testdata2"),
                ("dir/test", "testdata-dir"),
            ] {
                let mut f = artifact.file(name).expect("Testfile not available");
                assert_eq!(f.name().unwrap(), name);
                let mut data = Vec::new();
                f.read_to_end(&mut data).expect("Failed to read content");
                assert_eq!(expected.as_bytes(), &*data);
            }

            /* Try reading first data file a second time */
            let mut f = artifact.file("test").expect("Testfile not available");
            assert_eq!(f.name().unwrap(), "test");
            let mut data = Vec::new();
            f.read_to_end(&mut data).expect("Failed to read content");
            assert_eq!("testdata".as_bytes(), &*data);
        }
        Download()
    }
}

#[async_trait::async_trait]
impl JobHandler for Download {
    async fn step(&mut self, _script: &[String], _phase: Phase) -> JobResult {
        Ok(())
    }
}

#[tokio::test]
async fn upload_download() {
    let mock = GitlabRunnerMock::start().await;
    mock.set_inject_artifact_download_failures(2);

    let mut upload = mock.job_builder("upload artifact".to_string());
    upload.add_step(
        MockJobStepName::Script,
        vec!["dummy".to_string()],
        3600,
        MockJobStepWhen::OnSuccess,
        false,
    );
    upload.add_artifact_paths(vec![
        "dir".to_string(),
        "./*2".to_string(),
        "test/".to_string(),
    ]);
    let upload = upload.build();
    mock.enqueue_job(upload.clone());

    let mut download = mock.job_builder("download artifact".to_string());
    download.dependency(upload.clone());
    download.add_step(
        MockJobStepName::Script,
        vec!["dummy".to_string()],
        3600,
        MockJobStepWhen::OnSuccess,
        false,
    );

    let download = download.build();

    mock.enqueue_job(download.clone());

    let dir = tempfile::tempdir().unwrap();
    let (layer, jobs) = GitlabLayer::new();
    let subscriber = Registry::default().with(layer);
    let mut runner = RunnerBuilder::new(mock.uri(), mock.runner_token(), dir.path(), jobs)
        .build()
        .await;

    async {
        // Upload job comes first
        let got_job = runner
            .request_job(|_job| async move { Ok(Upload()) })
            .await
            .unwrap();
        assert!(got_job);
        runner.wait_for_space(1).await;
        assert_eq!(MockJobState::Success, upload.state());

        let got_job = runner
            .request_job(|job| async move { Ok(Download::new(job).await) })
            .await
            .unwrap();
        assert!(got_job);
        runner.wait_for_space(1).await;
        assert_eq!(MockJobState::Success, download.state());
    }
    .with_subscriber(subscriber)
    .await;
}

#[tokio::test]
async fn download_file_backed_artifact() {
    let mock = GitlabRunnerMock::start().await;
    let definition = vec![b'x'; MAX_IN_MEMORY_ARTIFACT_SIZE + 1];
    let mut archive = ZipWriter::new(Cursor::new(Vec::new()));
    archive
        .start_file(
            "lava/testjob.yaml",
            SimpleFileOptions::default().compression_method(CompressionMethod::Stored),
        )
        .unwrap();
    archive.write_all(&definition).unwrap();
    let producer = mock.add_completed_job(
        "producer".to_string(),
        archive.finish().unwrap().into_inner(),
    );

    let mut consumer = mock.job_builder("download artifact".to_string());
    consumer.dependency(producer);
    consumer.add_step(
        MockJobStepName::Script,
        vec!["dummy".to_string()],
        3600,
        MockJobStepWhen::OnSuccess,
        false,
    );
    let consumer = consumer.build();
    mock.enqueue_job(consumer.clone());

    let dir = tempfile::tempdir().unwrap();
    let (layer, jobs) = GitlabLayer::new();
    let subscriber = Registry::default().with(layer);
    let mut runner = RunnerBuilder::new(mock.uri(), mock.runner_token(), dir.path(), jobs)
        .build()
        .await;

    async {
        let got_job = runner
            .request_job(|job| async move {
                let dependency = job.dependencies().next().unwrap();
                assert!(dependency.artifact_size().unwrap() > MAX_IN_MEMORY_ARTIFACT_SIZE);
                let mut artifact = dependency.download().await.unwrap().unwrap();
                let mut file = artifact.file("lava/testjob.yaml").unwrap();
                let mut contents = Vec::new();
                file.read_to_end(&mut contents).unwrap();
                assert_eq!(contents, definition);
                Ok(Download())
            })
            .await
            .unwrap();
        assert!(got_job);
        runner.wait_for_space(1).await;
        assert_eq!(MockJobState::Success, consumer.state());
    }
    .with_subscriber(subscriber)
    .await;
}

#[tokio::test]
async fn multiple_upload() {
    let mock = GitlabRunnerMock::start().await;
    let mut upload = mock.job_builder("multiple uploads".to_string());

    upload.add_step(
        MockJobStepName::Script,
        vec!["dummy".to_string()],
        3600,
        MockJobStepWhen::OnSuccess,
        false,
    );

    upload.add_artifact(
        None,
        false,
        vec!["*".to_string()],
        Some(MockJobArtifactWhen::OnSuccess),
        "archive".to_string(),
        Some("zip".to_string()),
        None,
    );

    upload.add_artifact(
        Some("junit".to_string()),
        false,
        vec!["test2".to_string()],
        Some(MockJobArtifactWhen::Always),
        "junit".to_string(),
        Some("gzip".to_string()),
        None,
    );

    let upload = upload.build();
    mock.enqueue_job(upload.clone());

    let mut download = mock.job_builder("download artifact".to_string());
    download.dependency(upload.clone());
    download.add_step(
        MockJobStepName::Script,
        vec!["dummy".to_string()],
        3600,
        MockJobStepWhen::OnSuccess,
        false,
    );

    let download = download.build();

    mock.enqueue_job(download.clone());

    let dir = tempfile::tempdir().unwrap();
    let (layer, jobs) = GitlabLayer::new();
    let subscriber = Registry::default().with(layer);
    let mut runner = RunnerBuilder::new(mock.uri(), mock.runner_token(), dir.path(), jobs)
        .build()
        .await;

    async {
        let got_job = runner
            .request_job(|_job| async move { Ok(Upload()) })
            .await
            .unwrap();
        assert!(got_job);
        runner.wait_for_space(1).await;
        assert_eq!(MockJobState::Success, upload.state());

        let mut saw_zip = false;
        let mut saw_gzip = false;
        for artifact in upload.uploaded_artifacts() {
            match artifact.filename.as_deref() {
                Some("default.zip") => {
                    assert_eq!(artifact.artifact_format.as_deref(), Some("zip"));
                    assert_eq!(artifact.artifact_type.as_deref(), Some("archive"));
                    let mut z = ZipArchive::new(std::io::Cursor::new(artifact.data.as_slice()))
                        .expect("failed to open zip archive");
                    saw_zip = true;
                    assert_eq!(z.len(), 3);
                    for ix in 0..z.len() {
                        let mut f = z.by_index(ix).expect("failed to get zip file");
                        match f.name().unwrap().as_ref() {
                            "test" => {
                                let mut data = Vec::new();
                                f.read_to_end(&mut data).expect("failed to read zip file");
                                assert_eq!(b"testdata", data.as_slice());
                            }
                            "test2" => {
                                let mut data = Vec::new();
                                f.read_to_end(&mut data).expect("failed to read zip file");
                                assert_eq!(b"testdata2", data.as_slice());
                            }
                            "dir/test" => {
                                let mut data = Vec::new();
                                f.read_to_end(&mut data).expect("failed to read zip file");
                                assert_eq!(b"testdata-dir", data.as_slice());
                            }
                            _ => {
                                unreachable!("unknown file in archive");
                            }
                        }
                    }
                }
                Some("junit.gz") => {
                    assert_eq!(artifact.artifact_format.as_deref(), Some("gzip"));
                    assert_eq!(artifact.artifact_type.as_deref(), Some("junit"));
                    saw_gzip = true;
                    let mut gz = GzDecoder::new(std::io::Cursor::new(artifact.data.as_slice()));
                    let mut data = Vec::new();
                    gz.read_to_end(&mut data).expect("failed to read gzip file");
                    assert_eq!(b"testdata2", data.as_slice());
                }
                _ => {
                    unreachable!("unknown artifact type in archive");
                }
            }
        }

        assert!(saw_zip, "No zip file was uploaded");
        assert!(saw_gzip, "No gzip file was uploaded");

        let got_job = runner
            .request_job(|job| async move { Ok(Download::new(job).await) })
            .await
            .unwrap();
        assert!(got_job);
        runner.wait_for_space(1).await;
        assert_eq!(MockJobState::Success, download.state());
    }
    .with_subscriber(subscriber)
    .await;
}

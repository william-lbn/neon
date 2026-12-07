use std::sync::{Arc, Mutex};

/// 追踪由一个 PageStream 发起且可能在请求方退出后继续的层下载。
/// 等待其他流已发起的共享下载不会登记为当前流的新下载。
#[derive(Clone, Default)]
pub(crate) struct PageStreamDownloads(Arc<Mutex<DownloadState>>);

#[derive(Clone, Copy)]
pub(crate) struct DownloadSummary {
    pub(crate) started: u64,
    pub(crate) initialized: u64,
}

type Report = Box<dyn FnOnce(DownloadSummary) + Send>;

#[derive(Default)]
struct DownloadState {
    started: u64,
    active: u64,
    initialized: u64,
    sealed: bool,
    report: Option<Report>,
}

impl PageStreamDownloads {
    pub(crate) fn begin(&self) -> Result<LayerDownload, ()> {
        let mut state = self.0.lock().unwrap();
        if state.sealed {
            return Err(());
        }
        state.started += 1;
        state.active += 1;
        Ok(LayerDownload {
            downloads: self.clone(),
            initialized: false,
        })
    }

    /// 本地读路径退出后封存记录。最后一个已登记的工作退出后发布回执，
    /// 避免让常规 PageStream 的断开受后台存储重试拖延。
    pub(crate) fn seal(self, report: impl FnOnce(DownloadSummary) + Send + 'static) {
        let ready = {
            let mut state = self.0.lock().unwrap();
            assert!(!state.sealed);
            state.sealed = true;
            if state.started == 0 {
                return;
            }
            state.report = Some(Box::new(report));
            state.take_ready()
        };
        DownloadState::publish(ready);
    }
}

impl DownloadState {
    fn take_ready(&mut self) -> Option<(Report, DownloadSummary)> {
        if self.active != 0 {
            return None;
        }
        self.report.take().map(|report| {
            (
                report,
                DownloadSummary {
                    started: self.started,
                    initialized: self.initialized,
                },
            )
        })
    }

    fn publish(ready: Option<(Report, DownloadSummary)>) {
        if let Some((report, summary)) = ready {
            report(summary);
        }
    }
}

pub(crate) struct LayerDownload {
    downloads: PageStreamDownloads,
    initialized: bool,
}

impl LayerDownload {
    pub(crate) fn complete(&mut self) {
        self.initialized = true;
    }
}

impl Drop for LayerDownload {
    fn drop(&mut self) {
        let ready = {
            let mut state = self.downloads.0.lock().unwrap();
            state.active -= 1;
            state.initialized += u64::from(self.initialized);
            state.take_ready()
        };
        DownloadState::publish(ready);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn original_stream_reports_abandoned_download_as_unconfirmed() {
        let downloads = PageStreamDownloads::default();
        let abandoned = downloads.begin().unwrap();
        let mut initialized = downloads.begin().unwrap();
        initialized.complete();
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        downloads.clone().seal(move |result| assert!(tx.send(result).is_ok()));
        assert!(downloads.begin().is_err());
        drop(initialized);
        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        drop(abandoned);
        let result = rx.try_recv().unwrap();
        assert_eq!((result.started, result.initialized), (2, 1));
    }
}

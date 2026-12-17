//! 目录监控的整理准入端口（`mp-monitor` 的 [`TransferIntake`]）。
//!
//! Python 目录监控在分发器里直接调用 `TransferChain().do_transfer(fileitem=…, mtype=…)`：其余参数取缺省值
//! （`background=True`，进入整理队列），返回值被忽略，只有抛出的异常会登记到监控的待重试队列。这里以
//! [`TransferRequest::new`] 的缺省参数调用 [`TransferFlow::do_transfer`]，工作流错误（Python 中的异常）
//! 以错误文本返回给分发器。

use std::sync::Arc;

use mp_monitor::dispatcher::BoxFuture;
use mp_monitor::{TransferIntake, TransferSubmission};

use crate::workflow::{TransferFlow, TransferRequest};

/// 把目录监控提交交给整理工作流。
#[derive(Debug, Clone)]
pub struct FlowIntake {
    flow: Arc<TransferFlow>,
}

impl FlowIntake {
    /// 包装整理工作流。
    #[must_use]
    pub fn new(flow: Arc<TransferFlow>) -> Self {
        Self { flow }
    }
}

impl TransferIntake for FlowIntake {
    fn submit(&self, submission: TransferSubmission) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            let mut request = TransferRequest::new(submission.fileitem);
            request.mtype = submission.mtype;
            self.flow
                .do_transfer(request, None)
                .await
                .map(|_| ())
                .map_err(|error| error.to_string())
        })
    }
}

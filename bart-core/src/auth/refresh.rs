use crate::runtime::Services;

impl Services {
    pub(crate) async fn refresh<T: Send + 'static, E: Send + 'static>(
        &self,
        interrupted: impl FnOnce() -> E,
        refresh: impl Future<Output = Result<T, E>> + Send + 'static,
    ) -> Result<T, E> {
        let (send, receive) = tokio::sync::oneshot::channel();
        let active = self.refreshes.subscribe();
        let sink = self.sink.clone();
        tokio::spawn(async move {
            if let Err(Err(_)) = send.send(refresh.await) {
                sink.report(format_args!(
                    "bart: a credential refresh failed; sign in again if the next request fails"
                ));
            }
            drop(active);
        });
        receive.await.map_err(|_| interrupted())?
    }
}

#[cfg(test)]
pub(crate) mod mock;

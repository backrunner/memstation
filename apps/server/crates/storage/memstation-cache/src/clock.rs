use std::time::Instant;

#[cfg(test)]
use std::sync::Arc;

/// Monotonic clock abstraction.
///
/// In non-test builds this is a zero-sized single-variant enum so reading the
/// current time compiles directly to [`Instant::now`] with zero overhead.
#[derive(Clone)]
pub(crate) enum Clock {
    System,
    #[cfg(test)]
    Mock(Arc<dyn Fn() -> Instant + Send + Sync>),
}

impl Clock {
    #[inline]
    pub(crate) fn system() -> Self {
        Self::System
    }

    #[cfg(test)]
    pub(crate) fn mock(now: impl Fn() -> Instant + Send + Sync + 'static) -> Self {
        Self::Mock(Arc::new(now))
    }

    #[inline]
    pub(crate) fn now(&self) -> Instant {
        match self {
            Self::System => Instant::now(),
            #[cfg(test)]
            Self::Mock(now) => now(),
        }
    }
}

//! Callbacks of queued generations: `then()` and `catch()` of PHP's `QueuedAgentResponse`,
//! `QueuedImageResponse`, `QueuedAudioResponse` and `QueuedTranscriptionResponse`.
//!
//! PHP serializes closures into the job. Rust can't, so a callback is a serializable type that
//! implements [`QueuedThen`] or [`QueuedCatch`] and is registered with
//! [`queued_then!`](crate::queued_then) or [`queued_catch!`](crate::queued_catch); the job stores
//! its name and fields, and the worker runs it.
//!
//! ```ignore
//! #[derive(Serialize, Deserialize)]
//! struct StoreAvatar { user_id: i64 }
//!
//! impl QueuedThen<ImageResponse> for StoreAvatar {
//!     async fn call(self, image: &ImageResponse) -> laravel::Result<()> {
//!         image.store_as("avatars", Some(&format!("{}.png", self.user_id)), None).await?;
//!         Ok(())
//!     }
//! }
//!
//! laravel_ai::queued_then!(StoreAvatar => ImageResponse);
//!
//! Image::of("A cat")?.queue().then(StoreAvatar { user_id: 1 }).await?;
//! ```

use std::any::Any;
use std::future::{Future, IntoFuture};
use std::marker::PhantomData;
use std::pin::Pin;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::AiError;

/// Runs with the response once a queued generation succeeded: `then(fn ($response) => ...)`.
pub trait QueuedThen<R>: Serialize + DeserializeOwned + Send + Sync + 'static {
    /// Called with the response.
    fn call(self, response: &R) -> impl Future<Output = laravel::Result<()>> + Send;
}

/// Runs with the error once a queued generation failed for good: `catch(fn ($e) => ...)`.
pub trait QueuedCatch: Serialize + DeserializeOwned + Send + Sync + 'static {
    /// Called with the error.
    fn call(self, error: &laravel::Error) -> impl Future<Output = laravel::Result<()>> + Send;
}

/// The name a callback type is registered under.
#[doc(hidden)]
pub trait RegisteredThen<R>: QueuedThen<R> {
    const NAME: &'static str;
}

/// The name a callback type is registered under.
#[doc(hidden)]
pub trait RegisteredCatch: QueuedCatch {
    const NAME: &'static str;
}

type Response<'a> = &'a (dyn Any + Send + Sync);
type Run<'a> = Pin<Box<dyn Future<Output = laravel::Result<()>> + Send + 'a>>;

/// A `then` callback type, registered with [`queued_then!`](crate::queued_then).
#[doc(hidden)]
pub struct ThenRegistration {
    pub name: &'static str,
    pub run: for<'a> fn(Value, Response<'a>) -> Run<'a>,
}

/// A `catch` callback type, registered with [`queued_catch!`](crate::queued_catch).
#[doc(hidden)]
pub struct CatchRegistration {
    pub name: &'static str,
    pub run: for<'a> fn(Value, &'a laravel::Error) -> Run<'a>,
}

inventory::collect!(ThenRegistration);
inventory::collect!(CatchRegistration);

/// Runs a registered `then` callback with a response of the type it was registered for.
#[doc(hidden)]
pub fn run_then<'a, T: QueuedThen<R>, R: 'static>(payload: Value, response: Response<'a>) -> Run<'a> {
    Box::pin(async move {
        let callback: T = serde_json::from_value(payload)?;
        let response = response.downcast_ref::<R>().ok_or_else(|| {
            AiError::Unsupported(format!(
                "The queued callback [{}] expects a [{}] response.",
                std::any::type_name::<T>(),
                std::any::type_name::<R>()
            ))
        })?;
        callback.call(response).await
    })
}

/// Runs a registered `catch` callback.
#[doc(hidden)]
pub fn run_catch<T: QueuedCatch>(payload: Value, error: &laravel::Error) -> Run<'_> {
    Box::pin(async move {
        let callback: T = serde_json::from_value(payload)?;
        callback.call(error).await
    })
}

/// Registers a `then` callback type: `queued_then!(Type => ResponseType)`.
#[macro_export]
macro_rules! queued_then {
    ($ty:ty => $response:ty) => {
        impl $crate::queued::RegisteredThen<$response> for $ty {
            const NAME: &'static str = ::core::concat!("then:", ::core::module_path!(), "::", ::core::stringify!($ty));
        }

        $crate::__private::inventory::submit! {
            $crate::queued::ThenRegistration {
                name: ::core::concat!("then:", ::core::module_path!(), "::", ::core::stringify!($ty)),
                run: $crate::queued::run_then::<$ty, $response>,
            }
        }
    };
}

/// Registers a `catch` callback type: `queued_catch!(Type)`.
#[macro_export]
macro_rules! queued_catch {
    ($ty:ty) => {
        impl $crate::queued::RegisteredCatch for $ty {
            const NAME: &'static str = ::core::concat!("catch:", ::core::module_path!(), "::", ::core::stringify!($ty));
        }

        $crate::__private::inventory::submit! {
            $crate::queued::CatchRegistration {
                name: ::core::concat!("catch:", ::core::module_path!(), "::", ::core::stringify!($ty)),
                run: $crate::queued::run_catch::<$ty>,
            }
        }
    };
}

/// A callback as the job stores it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Callbacks {
    then: Vec<(String, Value)>,
    catch: Vec<(String, Value)>,
}

impl Callbacks {
    /// `withCallbacks()`: runs the `then` callbacks with the response, in order.
    pub(crate) async fn then(&self, response: Response<'_>) -> laravel::Result<()> {
        for (name, payload) in &self.then {
            let registration = inventory::iter::<ThenRegistration>
                .into_iter()
                .find(|registration| registration.name == name)
                .ok_or_else(|| AiError::Unsupported(format!("The queued callback [{name}] isn't registered.")))?;
            (registration.run)(payload.clone(), response).await?;
        }
        Ok(())
    }

    /// `failed()`: runs the `catch` callbacks with the error, in order.
    pub(crate) async fn catch(&self, error: &laravel::Error) -> laravel::Result<()> {
        for (name, payload) in &self.catch {
            let registration = inventory::iter::<CatchRegistration>
                .into_iter()
                .find(|registration| registration.name == name)
                .ok_or_else(|| AiError::Unsupported(format!("The queued callback [{name}] isn't registered.")))?;
            (registration.run)(payload.clone(), error).await?;
        }
        Ok(())
    }
}

type Dispatch = Box<dyn FnOnce(Callbacks) -> Pin<Box<dyn Future<Output = laravel::Result<()>> + Send>> + Send>;

/// A queued generation, dispatched when awaited: `QueuedAgentResponse`, `QueuedImageResponse`,
/// `QueuedAudioResponse` and `QueuedTranscriptionResponse`. `R` is the response the `then`
/// callbacks get.
#[must_use = "a queued generation is dispatched when it's awaited"]
pub struct QueuedResponse<R> {
    callbacks: Callbacks,
    dispatch: Result<Dispatch, laravel::Error>,
    response: PhantomData<fn(R)>,
}

impl<R: 'static> QueuedResponse<R> {
    pub(crate) fn new(dispatch: Result<Dispatch, laravel::Error>) -> Self {
        Self {
            callbacks: Callbacks::default(),
            dispatch,
            response: PhantomData,
        }
    }

    pub(crate) fn dispatching<F, Fut>(dispatch: F) -> Self
    where
        F: FnOnce(Callbacks) -> Fut + Send + 'static,
        Fut: Future<Output = laravel::Result<()>> + Send + 'static,
    {
        Self::new(Ok(Box::new(move |callbacks| Box::pin(dispatch(callbacks)))))
    }

    pub(crate) fn failed(error: laravel::Error) -> Self {
        Self::new(Err(error))
    }

    /// Runs `callback` with the response once the job succeeded: `then()`.
    pub fn then<C: RegisteredThen<R>>(mut self, callback: C) -> Self {
        match serde_json::to_value(callback) {
            Ok(payload) => self.callbacks.then.push((C::NAME.to_owned(), payload)),
            Err(error) => self.dispatch = Err(error.into()),
        }
        self
    }

    /// Runs `callback` with the error once the job failed for good: `catch()`.
    pub fn catch<C: RegisteredCatch>(mut self, callback: C) -> Self {
        match serde_json::to_value(callback) {
            Ok(payload) => self.callbacks.catch.push((C::NAME.to_owned(), payload)),
            Err(error) => self.dispatch = Err(error.into()),
        }
        self
    }
}

impl<R: 'static> IntoFuture for QueuedResponse<R> {
    type Output = laravel::Result<()>;
    type IntoFuture = Pin<Box<dyn Future<Output = Self::Output> + Send>>;

    fn into_future(self) -> Self::IntoFuture {
        match self.dispatch {
            Ok(dispatch) => dispatch(self.callbacks),
            Err(error) => Box::pin(async move { Err(error) }),
        }
    }
}

use crate::{Configured, Event, ModelContext, ModelName, ModelResponse, ModelsErrorKind};
use core::convert::Infallible;

/// Experimental alternative to generation for a harness that owns the turn.
pub trait TurnDriver {
    /// A live turn. Dropping it must abandon the attempt.
    type Session;

    /// Failures use model recovery policy, but not model input repair.
    type Error: crate::Error<ModelsErrorKind> + Send + 'static;

    /// Selects roles to drive instead of looking up their model.
    fn handles(&self, model: &Configured<ModelName>) -> bool;

    /// Runs until the next call boundary or the end of the turn.
    ///
    /// History is authoritative, newest event first. A session is only a hint from a
    /// committed yield. It may be absent even mid-turn. Check it against current context
    /// and history before resuming. Never execute calls from history.
    ///
    /// # Errors
    ///
    /// Returns an error if the attempt could not produce a complete step.
    fn step(
        &self,
        context: &ModelContext,
        history: &[Event],
        session: Option<Self::Session>,
    ) -> impl Future<Output = Result<TurnStep<Self::Session>, Self::Error>> + Send;
}

/// A response to commit before continuing the harness or finishing the turn.
pub enum TurnStep<S> {
    /// Commit calls and resume when no synchronous calls remain.
    Yield(ModelResponse, S),
    /// Commit the final response, which must not contain synchronous calls.
    Complete(ModelResponse),
}

pub struct NoDriver;

impl TurnDriver for NoDriver {
    type Session = ();
    type Error = Infallible;

    fn handles(&self, _: &Configured<ModelName>) -> bool {
        false
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "the default runtime never selects a driver"
    )]
    async fn step(
        &self,
        _: &ModelContext,
        _: &[Event],
        _: Option<()>,
    ) -> Result<TurnStep<()>, Infallible> {
        unreachable!()
    }
}

use std::{ops::Deref, sync::OnceLock};

use objc2::{
    AnyThread, DefinedClass, Message, define_class, msg_send, rc::Retained, runtime::ProtocolObject,
};
use objc2_foundation::{NSError, NSObject, NSObjectProtocol};
use objc2_screen_capture_kit::{
    SCContentFilter, SCContentSharingPicker, SCContentSharingPickerConfiguration,
    SCContentSharingPickerMode, SCContentSharingPickerObserver, SCStream,
};

use crate::recorder::version;

#[derive(Debug, snafu::Snafu)]
pub struct PickContentError(InnerPickContentError);

#[derive(Debug, snafu::Snafu)]
enum InnerPickContentError {
    #[snafu(transparent)]
    UnsupportedOsVersion {
        source: version::UnsupportedOSVersionError,
    },

    #[snafu(display("user cancelled content selection"))]
    UserCancelled,

    #[snafu(context(false), display("content picker failed"))]
    Failed { source: Retained<NSError> },
}

impl PickContentError {
    pub fn kind(&self) -> PickContentErrorKind {
        match self.0 {
            InnerPickContentError::UserCancelled => PickContentErrorKind::UserCancelled,
            _ => PickContentErrorKind::Internal,
        }
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum PickContentErrorKind {
    UserCancelled,
    Internal,
}

#[derive(Clone, Debug)]
pub struct ContentFilter(pub(crate) Retained<SCContentFilter>);

// SAFETY: SCContentFilter should be immutable.
unsafe impl Send for ContentFilter {}
unsafe impl Sync for ContentFilter {}

impl Deref for ContentFilter {
    type Target = SCContentFilter;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl ContentFilter {
    /// Creates filter from an Apple `SCContentFilter`.
    pub fn from(filter: &SCContentFilter) -> Self {
        Self(filter.retain())
    }
    /// Either picks a single window or a single display.
    pub fn pick() -> Result<Self, PickContentError> {
        version::is_supported()?;

        // https://github.com/JXA-Cookbook/JXA-Cookbook/issues/27#issuecomment-277517668
        // Initialize Core Graphics. Otherwise, selecting a specific window will crash.
        let _ = objc2_core_graphics::CGMainDisplayID();

        let observer = Observer::new();

        let config = unsafe { SCContentSharingPickerConfiguration::new() };
        unsafe {
            config.setAllowedPickerModes(SCContentSharingPickerMode::all());
            config.setAllowsChangingSelectedContent(false);
        }

        let picker = unsafe { SCContentSharingPicker::sharedPicker() };
        unsafe {
            picker.setDefaultConfiguration(&config);
            picker.setActive(true);
            picker.addObserver(ProtocolObject::from_ref(&*observer));
            picker.present();
        }

        let filter = match observer.ivars().filter.wait() {
            PickResult::Picked(filter) => Ok(filter.to_owned()),
            PickResult::Failed(error) => Err(error.to_owned().into()),
            PickResult::Cancelled => Err(UserCancelledSnafu.build()),
        };

        unsafe {
            picker.removeObserver(ProtocolObject::from_ref(&*observer));
            picker.setActive(false);
        }

        Ok(filter?)
    }
}

struct ObserverIVars {
    filter: OnceLock<PickResult>,
}

enum PickResult {
    Picked(ContentFilter),
    Failed(Retained<NSError>),
    Cancelled,
}

impl ObserverIVars {
    fn new() -> Self {
        Self {
            filter: OnceLock::new(),
        }
    }
    fn handle_cancel(&self) {
        let _ = self.filter.set(PickResult::Cancelled);
    }

    fn handle_update(&self, filter: &SCContentFilter) {
        let filter = ContentFilter(filter.retain());
        let _ = self.filter.set(PickResult::Picked(filter));
    }

    fn handle_fail(&self, error: &NSError) {
        let _ = self.filter.set(PickResult::Failed(error.retain()));
    }
}

define_class!(
    #[unsafe(super(NSObject))]
    #[ivars = ObserverIVars]

    struct Observer;

    unsafe impl NSObjectProtocol for Observer {}

    unsafe impl SCContentSharingPickerObserver for Observer {
        /// Tells the observer that a sharing picker canceled selection for a stream.
        #[unsafe(method(contentSharingPicker:didCancelForStream:))]
        fn did_cancel(&self, _picker: &SCContentSharingPicker, _stream: Option<&SCStream>) {
            self.ivars().handle_cancel();
        }

        /// Tells the observer that a sharing picker updated the content filter for a stream.
        #[unsafe(method(contentSharingPicker:didUpdateWithFilter:forStream:))]
        fn did_update(
            &self,
            _picker: &SCContentSharingPicker,
            filter: &SCContentFilter,
            _stream: Option<&SCStream>,
        ) {
            self.ivars().handle_update(filter);
        }

        /// Tells the observer that a sharing picker was unable to start.
        #[unsafe(method(contentSharingPickerStartDidFailWithError:))]
        fn did_fail(&self, error: &NSError) {
            self.ivars().handle_fail(error);
        }
    }
);

impl Observer {
    fn new() -> Retained<Self> {
        let this = Self::alloc().set_ivars(ObserverIVars::new());
        unsafe { msg_send![super(this), init] }
    }
}

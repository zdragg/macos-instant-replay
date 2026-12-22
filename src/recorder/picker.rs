use std::{
    ops::Deref,
    sync::mpsc::{Receiver, SyncSender},
};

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
    #[snafu(context(false), display("content picker failed"))]
    Failed { source: Retained<NSError> },
}

#[derive(Clone, Debug)]
pub struct ContentFilter(pub(crate) Retained<SCContentFilter>);

// SAFETY: ScreenCaptureKit probably creates a new SCContentFilter on each did_update(),
// so it probably doesn't hold a reference to a filter that it already provided.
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
    /// Either picks a single window or a single display. Returns `Ok(None)` if user cancelled selection.
    pub fn pick() -> Result<Option<Self>, PickContentError> {
        version::is_supported()?;

        // https://github.com/JXA-Cookbook/JXA-Cookbook/issues/27#issuecomment-277517668
        // Initialize Core Graphics. Otherwise, selecting a specific window will crash.
        let _ = objc2_core_graphics::CGMainDisplayID();

        let observer = Observer::new();

        let config = unsafe { SCContentSharingPickerConfiguration::new() };
        unsafe {
            config.setAllowedPickerModes(SCContentSharingPickerMode::all());
        }

        let picker = unsafe { SCContentSharingPicker::sharedPicker() };
        unsafe {
            picker.setDefaultConfiguration(&config);
            picker.setActive(true);
            picker.addObserver(ProtocolObject::from_ref(&*observer));
            picker.present();
        }

        let filter = observer.ivars().filter_rx.recv().unwrap();
        unsafe {
            picker.removeObserver(ProtocolObject::from_ref(&*observer));
            picker.setActive(false);
        }

        Ok(filter?)
    }
}

struct ObserverIVars {
    filter_tx: SyncSender<Result<Option<ContentFilter>, InnerPickContentError>>,
    filter_rx: Receiver<Result<Option<ContentFilter>, InnerPickContentError>>,
}

impl ObserverIVars {
    fn new() -> Self {
        let (filter_tx, filter_rx) = std::sync::mpsc::sync_channel(1);
        Self {
            filter_tx,
            filter_rx,
        }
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
        fn did_cancel(&self, picker: &SCContentSharingPicker, stream: Option<&SCStream>) {
            self.ivars().filter_tx.send(Ok(None)).unwrap();
        }

        /// Tells the observer that a sharing picker updated the content filter for a stream.
        #[unsafe(method(contentSharingPicker:didUpdateWithFilter:forStream:))]
        fn did_update(
            &self,
            picker: &SCContentSharingPicker,
            filter: &SCContentFilter,
            stream: Option<&SCStream>,
        ) {
            // Print filter address. If it returns different addresses on each did_update(),
            // then ScreenCaptureKit makes a new SCContentFilter every time.
            // println!("{:?}", filter as *const _);
            let filter = ContentFilter(filter.retain());
            self.ivars().filter_tx.send(Ok(Some(filter))).unwrap();
        }

        /// Tells the observer that a sharing picker was unable to start.
        #[unsafe(method(contentSharingPickerStartDidFailWithError:))]
        fn did_fail(&self, error: &NSError) {
            let error = error.retain();
            self.ivars().filter_tx.send(Err(error.into())).unwrap();
        }
    }
);

impl Observer {
    fn new() -> Retained<Self> {
        let this = Self::alloc().set_ivars(ObserverIVars::new());
        unsafe { msg_send![super(this), init] }
    }
}

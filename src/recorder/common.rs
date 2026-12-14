use std::ops::Deref;

use objc2_core_foundation::{CFBoolean, CFDictionary, CFRetained, CFString, CFType};
use objc2_core_media::{CMSampleBuffer, kCMSampleAttachmentKey_NotSync};

#[derive(Clone)]
pub(super) struct SendSampleBuffer {
    pub(super) data: CFRetained<CMSampleBuffer>,
    pub(super) kind: SampleBufferKind,
}

#[derive(Clone, Copy)]
pub(super) enum SampleBufferKind {
    Video,
    Audio,
}

impl Deref for SendSampleBuffer {
    type Target = CMSampleBuffer;
    fn deref(&self) -> &Self::Target {
        &self.data
    }
}

// SAFETY: CMSampleBuffer probably wouldn't be modified after the encoding completes
unsafe impl Send for SendSampleBuffer {}
unsafe impl Sync for SendSampleBuffer {}

// <https://developer.apple.com/documentation/coremedia/kcmsampleattachmentkey_notsync>
pub(super) fn is_keyframe(buffer: &CMSampleBuffer) -> bool {
    let Some(attachments) = (unsafe { buffer.sample_attachments_array(false) }) else {
        return false;
    };
    // SAFETY: All sample keys are CFStrings. <https://developer.apple.com/documentation/coremedia/sample-attachment-keys>
    let attachments = unsafe { attachments.cast_unchecked::<CFDictionary<CFString, CFType>>() };

    // The buffer is guaranteed to have one and only one sample
    // (from the check on the sender side of the channel)
    // which means that there should be one and only one attachment.
    let dict = attachments.get(0).unwrap();
    match dict.get(unsafe { kCMSampleAttachmentKey_NotSync }) {
        Some(not_keyframe) => {
            let not_keyframe = CFRetained::downcast::<CFBoolean>(not_keyframe)
                .expect("The key kCMSampleAttachmentKey_NotSync should be mapped to a CFBoolean")
                .value();
            !not_keyframe
        }
        // No NotSync -> yes keyframe
        None => true,
    }
}

pub(crate) trait CheckStatus {
    fn check(self);
}

impl CheckStatus for i32 {
    #[track_caller]
    fn check(self) {
        assert_eq!(self, 0, "OSStatus error {self}");
    }
}

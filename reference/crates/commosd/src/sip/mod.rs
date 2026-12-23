//! SIP signalling and the calls themselves (Volume 7).
//!
//! [`server`] is the phone system: it registers phones, takes and places calls, and stays in the
//! middle of each one's signalling and audio. [`server::Exchange`] receives messages, over UDP or over
//! the connections of [`stream`], from whoever [`door`] lets in. [`message`] is the codec.
//!
//! Audio is relayed by [`leg`] and [`rtp`] (mixed by [`mix`] for conferences) and encrypted with SRTP
//! ([`srtp`], RFC 3711 `AES_CM_128_HMAC_SHA1_80`) separately towards each party, with a key that
//! travels in the signalling ([`sdes`], RFC 4568); so only where that is encrypted too.

pub mod codec;
pub mod conference;
pub mod digest;
pub mod door;
pub mod dtmf;
pub mod g711;
pub mod g722;
pub mod ivr;
pub mod leg;
pub mod message;
pub mod mix;
pub mod quality;
pub mod moh;
pub mod queuewait;
pub mod reboot;
pub mod rtp;
pub mod sdes;
pub mod server;
pub mod srtp;
pub mod srv;
pub mod stream;
pub mod transport;
pub mod webrtc;

pub use server::{Exchange, Lit, Services, Settings, SipServer};

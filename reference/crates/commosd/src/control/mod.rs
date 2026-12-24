//! Control plane — decides *what* happens (Volume 3 §1). Stateless services over the
//! [`crate::store::Store`]; they issue typed commands to the media plane and emit events
//! through the outbox.

pub mod agents;
pub mod backup;
pub mod billing;
pub mod callflow;
pub mod certificates;
pub mod configexport;
pub mod dest;
pub mod dialplan;
pub mod dialtable;
pub mod ivr;
pub mod keys;
pub mod messaging;
pub mod objects;
pub mod onboarding;
pub mod policy;
pub mod provisioning;
pub mod queue;
pub mod rating;
pub mod recordings;
pub mod realtime;
pub mod refresh;
pub mod registrations;
pub mod ringing;
pub mod ringplan;
pub mod routing;
pub mod smtp;
pub mod voicemail_email;
pub mod trunking;
pub mod voicemail;
pub mod webhook_delivery;
pub mod webhooks;
pub mod flow; // call flows as they run: opening hours, announcements, branches
pub mod rules; // who may call whom, as written by an administrator
pub mod parking; // parked calls
pub mod settings; // what was chosen in the dashboard, on top of pbx.yaml
pub mod audit; // who changed what
pub mod automations; // whenever this happens, do that
pub mod cache; // what an administrator has set up, in memory
pub mod identities; // PINs, and who is who
pub mod lockout; // making a guesser wait
pub mod phones; // phones coming and going
pub mod ai_jobs; // work for programs outside CommOS
pub mod exports; // call records as a spreadsheet
pub mod housekeeping; // what is looked at now and then

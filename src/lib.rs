pub mod admin;
#[cfg(not(browser))]
pub mod client;
pub mod clock;
pub mod css;
pub mod data;
#[cfg(browser)]
pub mod demo;
pub mod email;
pub mod guest_csv;
pub mod ical;
pub mod notify;
pub mod passkey;
pub mod password;
/// What differs between the server and the browser-only demo.
#[cfg_attr(browser, path = "platform_browser.rs")]
pub mod platform;
pub mod push;
pub mod snapshot;
pub mod state;
pub mod web;

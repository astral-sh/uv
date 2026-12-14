use std::fmt::{self, Display, Formatter};
use std::hash::BuildHasherDefault;
use std::sync::Arc;
use std::sync::RwLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use rustc_hash::{FxHashMap, FxHasher};
use tracing::trace;

use uv_once_map::OnceMap;
use uv_redacted::SafeUrl;

use crate::credentials::{Authentication, CredentialsFromUrlError, Username};
use crate::{Credentials, Realm};

type FxOnceMap<K, V> = OnceMap<K, V, BuildHasherDefault<FxHasher>>;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum FetchUrl {
    /// A full index URL
    Index(SafeUrl),
    /// A realm URL
    Realm(Realm),
}

impl Display for FetchUrl {
    fn fmt(&self, f: &mut Formatter) -> std::fmt::Result {
        match self {
            Self::Index(index) => Display::fmt(index, f),
            Self::Realm(realm) => Display::fmt(realm, f),
        }
    }
}

#[derive(Debug)] // All internal types are redacted.
pub struct CredentialsCache {
    generation: AtomicUsize,
    /// A cache per realm and username
    realms: RwLock<FxHashMap<(Realm, Username), Arc<Authentication>>>,
    /// A cache tracking the result of realm or index URL fetches from external services
    pub(crate) fetches: FxOnceMap<(FetchUrl, Username), Option<Arc<Authentication>>>,
    /// A cache per URL, uses a trie for efficient prefix queries.
    urls: RwLock<UrlTrie<Arc<Authentication>>>,
}

impl Default for CredentialsCache {
    fn default() -> Self {
        Self::new()
    }
}

impl CredentialsCache {
    /// Create a new cache.
    pub fn new() -> Self {
        Self {
            generation: AtomicUsize::new(0),
            fetches: FxOnceMap::default(),
            realms: RwLock::new(FxHashMap::default()),
            urls: RwLock::new(UrlTrie::new()),
        }
    }

    /// The generation changes when a URL or realm lookup can return different credentials.
    /// Only compare generations of the same cache.
    pub fn generation(&self) -> usize {
        self.generation.load(Ordering::Acquire)
    }

    /// Populate the global authentication store with credentials on a URL, if there are any.
    ///
    /// Returns `true` if the store was updated.
    pub fn store_credentials_from_url(
        &self,
        url: &SafeUrl,
    ) -> Result<bool, CredentialsFromUrlError> {
        if let Some(credentials) = Credentials::from_url(url)? {
            trace!("Caching credentials for `{url}`");
            self.insert(url, Arc::new(Authentication::from(credentials)));
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Store credentials for a URL and its realm.
    pub fn store_credentials(&self, url: &SafeUrl, credentials: Credentials) {
        trace!("Caching credentials for `{url}`");
        self.insert(url, Arc::new(Authentication::from(credentials)));
    }

    /// Return the credentials that should be used for a realm and username, if any.
    pub(crate) fn get_realm(
        &self,
        realm: Realm,
        username: Username,
    ) -> Option<Arc<Authentication>> {
        let realms = self.realms.read().unwrap();
        let given_username = username.is_some();
        let key = (realm, username);
        let realm_username = fmt::from_fn(|f| {
            let (realm, username) = &key;
            if let Some(username) = username.as_deref() {
                write!(f, "{username}@{realm}")
            } else {
                write!(f, "{realm}")
            }
        });

        let Some(credentials) = realms.get(&key).cloned() else {
            trace!("No credentials in cache for realm {realm_username}");
            return None;
        };

        if given_username && credentials.password().is_none() {
            // If given a username, don't return password-less credentials
            trace!("No password in cache for realm {realm_username}");
            return None;
        }

        trace!("Found cached credentials for realm {realm_username}");
        Some(credentials)
    }

    /// Return the cached credentials for a URL and username, if any.
    ///
    /// Note we do not cache per username, but if a username is passed we will confirm that the
    /// cached credentials have a username equal to the provided one — otherwise `None` is returned.
    /// If multiple usernames are used per URL, the realm cache should be queried instead.
    pub(crate) fn get_url(
        &self,
        url: &SafeUrl,
        username: &Username,
    ) -> Option<Arc<Authentication>> {
        let urls = self.urls.read().unwrap();
        let credentials = urls.get(url);
        if let Some(credentials) = credentials {
            if username.is_none() || username.as_deref() == credentials.username() {
                if username.is_some() && credentials.password().is_none() {
                    // If given a username, don't return password-less credentials
                    trace!("No password in cache for URL `{url}`");
                    return None;
                }
                trace!("Found cached credentials for URL `{url}`");
                return Some(credentials.clone());
            }
        }
        trace!("No credentials in cache for URL `{url}`");
        None
    }

    /// Update the cache with the given credentials.
    pub(crate) fn insert(&self, url: &SafeUrl, credentials: Arc<Authentication>) {
        // Do not cache empty credentials
        if credentials.is_empty() {
            return;
        }

        let mut realms = self.realms.write().unwrap();
        let mut urls = self.urls.write().unwrap();
        let mut changed = false;

        // Insert an entry for requests including the username
        let username = credentials.to_username();
        if username.is_some() {
            let realm = (Realm::from(url), username);
            changed |= Self::insert_realm(&mut realms, realm, &credentials);
        }

        // Insert an entry for requests with no username
        changed |= Self::insert_realm(
            &mut realms,
            (Realm::from(url), Username::none()),
            &credentials,
        );

        // Record the exact path even if it currently inherits the same credentials.
        // The parent prefix can be overwritten independently.
        changed |= !Self::same_credentials(urls.get(url), &credentials);
        urls.insert(url, credentials);
        if changed {
            self.generation.fetch_add(1, Ordering::Release);
        }
    }

    /// Return whether the credentials for this realm and username changed.
    fn insert_realm(
        realms: &mut FxHashMap<(Realm, Username), Arc<Authentication>>,
        key: (Realm, Username),
        credentials: &Arc<Authentication>,
    ) -> bool {
        // A username alone must not replace credentials with a password.
        if !credentials.is_authenticated()
            && realms
                .get(&key)
                .is_some_and(|existing| existing.password().is_some())
        {
            return false;
        }
        let previous = realms.insert(key, credentials.clone());
        !Self::same_credentials(previous.as_ref(), credentials)
    }

    /// Signers for the same cloud provider compare equal even for different accounts.
    /// Only reuse their responses when the signer itself is unchanged.
    fn same_credentials(
        previous: Option<&Arc<Authentication>>,
        credentials: &Arc<Authentication>,
    ) -> bool {
        previous.is_some_and(|previous| match credentials.as_ref() {
            Authentication::Credentials(_) => previous == credentials,
            Authentication::AwsSigner(_)
            | Authentication::GcsSigner(_)
            | Authentication::AzureSigner(_) => Arc::ptr_eq(previous, credentials),
        })
    }
}

#[derive(Debug)]
struct UrlTrie<T> {
    states: Vec<TrieState<T>>,
}

#[derive(Debug)]
struct TrieState<T> {
    children: Vec<(String, usize)>,
    value: Option<T>,
}

impl<T> Default for TrieState<T> {
    fn default() -> Self {
        Self {
            children: vec![],
            value: None,
        }
    }
}

impl<T> UrlTrie<T> {
    fn new() -> Self {
        let mut trie = Self { states: vec![] };
        trie.alloc();
        trie
    }

    /// Return the value for the longest matching path prefix in the same realm.
    fn get(&self, url: &SafeUrl) -> Option<&T> {
        let segments = url.path_segments()?;
        let mut state = 0;
        let mut longest_match = None;
        let realm = Realm::from(url).to_string();
        for component in [realm.as_str()]
            .into_iter()
            .chain(segments.filter(|item| !item.is_empty()))
        {
            let Some(next) = self.states[state].get(component) else {
                break;
            };
            state = next;
            if let Some(value) = &self.states[state].value {
                longest_match = Some(value);
            }
        }
        longest_match
    }

    fn insert(&mut self, url: &SafeUrl, value: T) {
        // Opaque URLs have no path hierarchy for prefix matching.
        let Some(segments) = url.path_segments() else {
            return;
        };
        let mut state = 0;
        let realm = Realm::from(url).to_string();
        for component in [realm.as_str()]
            .into_iter()
            .chain(segments.filter(|item| !item.is_empty()))
        {
            match self.states[state].index(component) {
                Ok(i) => state = self.states[state].children[i].1,
                Err(i) => {
                    let new_state = self.alloc();
                    self.states[state]
                        .children
                        .insert(i, (component.to_string(), new_state));
                    state = new_state;
                }
            }
        }
        self.states[state].value = Some(value);
    }

    fn alloc(&mut self) -> usize {
        let id = self.states.len();
        self.states.push(TrieState::default());
        id
    }
}

impl<T> TrieState<T> {
    fn get(&self, component: &str) -> Option<usize> {
        let i = self.index(component).ok()?;
        Some(self.children[i].1)
    }

    fn index(&self, component: &str) -> Result<usize, usize> {
        self.children
            .binary_search_by(|(label, _)| label.as_str().cmp(component))
    }
}

#[cfg(test)]
mod tests {
    use uv_redacted::SafeUrlError;

    use crate::Credentials;
    use crate::credentials::Password;

    use super::*;

    #[test]
    fn test_trie() {
        let credentials1 =
            Credentials::basic(Some("username1".to_string()), Some("password1".to_string()));
        let credentials2 =
            Credentials::basic(Some("username2".to_string()), Some("password2".to_string()));
        let credentials3 =
            Credentials::basic(Some("username3".to_string()), Some("password3".to_string()));
        let credentials4 =
            Credentials::basic(Some("username4".to_string()), Some("password4".to_string()));

        let mut trie = UrlTrie::new();
        trie.insert(
            &SafeUrl::parse("https://burntsushi.net").unwrap(),
            credentials1.clone(),
        );
        trie.insert(
            &SafeUrl::parse("https://astral.sh").unwrap(),
            credentials2.clone(),
        );
        trie.insert(
            &SafeUrl::parse("https://example.com/foo").unwrap(),
            credentials3.clone(),
        );
        trie.insert(
            &SafeUrl::parse("https://example.com/bar").unwrap(),
            credentials4.clone(),
        );

        let url = SafeUrl::parse("https://burntsushi.net/regex-internals").unwrap();
        assert_eq!(trie.get(&url), Some(&credentials1));

        let url = SafeUrl::parse("https://burntsushi.net/").unwrap();
        assert_eq!(trie.get(&url), Some(&credentials1));

        let url = SafeUrl::parse("https://astral.sh/about").unwrap();
        assert_eq!(trie.get(&url), Some(&credentials2));

        let url = SafeUrl::parse("https://example.com/foo").unwrap();
        assert_eq!(trie.get(&url), Some(&credentials3));

        let url = SafeUrl::parse("https://example.com/foo/").unwrap();
        assert_eq!(trie.get(&url), Some(&credentials3));

        let url = SafeUrl::parse("https://example.com/foo/bar").unwrap();
        assert_eq!(trie.get(&url), Some(&credentials3));

        let url = SafeUrl::parse("https://example.com/bar").unwrap();
        assert_eq!(trie.get(&url), Some(&credentials4));

        let url = SafeUrl::parse("https://example.com/bar/").unwrap();
        assert_eq!(trie.get(&url), Some(&credentials4));

        let url = SafeUrl::parse("https://example.com/bar/foo").unwrap();
        assert_eq!(trie.get(&url), Some(&credentials4));

        let url = SafeUrl::parse("https://example.com/about").unwrap();
        assert_eq!(trie.get(&url), None);

        let url = SafeUrl::parse("https://example.com/foobar").unwrap();
        assert_eq!(trie.get(&url), None);
    }

    #[test]
    fn test_trie_longest_prefix() -> Result<(), SafeUrlError> {
        let parent = SafeUrl::parse("https://example.com/team")?;
        let child = SafeUrl::parse("https://example.com/team/private/simple")?;
        let parent_credentials =
            Credentials::basic(Some("team".to_string()), Some("password1".to_string()));
        let child_credentials =
            Credentials::basic(Some("private".to_string()), Some("password2".to_string()));

        let mut trie = UrlTrie::new();
        trie.insert(&parent, parent_credentials.clone());
        trie.insert(&child, child_credentials.clone());

        assert_eq!(trie.get(&child), Some(&child_credentials));

        let url = SafeUrl::parse("https://example.com/team/private/simple/anyio")?;
        assert_eq!(trie.get(&url), Some(&child_credentials));

        let url = SafeUrl::parse("https://example.com/team/private/files")?;
        assert_eq!(trie.get(&url), Some(&parent_credentials));

        Ok(())
    }

    #[test]
    fn test_trie_opaque_url() -> Result<(), SafeUrlError> {
        let mut trie = UrlTrie::new();
        let url = SafeUrl::parse("git+https:foo")?;
        let credentials =
            Credentials::basic(Some("username".to_string()), Some("password".to_string()));

        assert_eq!(trie.get(&url), None);
        trie.insert(&url, credentials.clone());
        assert_eq!(trie.get(&url), None);

        // Opaque URLs must not share credentials with hierarchical URLs in the same realm.
        let base_url = SafeUrl::parse("git+https:/")?;
        assert_eq!(trie.get(&base_url), None);
        trie.insert(&base_url, credentials.clone());
        assert_eq!(trie.get(&url), None);
        assert_eq!(trie.get(&base_url), Some(&credentials));

        Ok(())
    }

    #[test]
    fn credentials_generation() -> Result<(), SafeUrlError> {
        let cache = CredentialsCache::new();
        let index = SafeUrl::parse("https://example.com/simple")?;
        let package = SafeUrl::parse("https://example.com/simple/demo/")?;
        let credentials = Credentials::basic(Some("user".into()), Some("password".into()));
        let anonymous = cache.generation();
        cache.store_credentials(&index, credentials.clone());
        let authenticated = cache.generation();
        assert_ne!(anonymous, authenticated);

        // Replaying the same configuration or caching a successful request is a no-op.
        cache.store_credentials(&index, credentials.clone());
        cache.store_credentials(&package, credentials.clone());
        assert_eq!(authenticated, cache.generation());

        cache.store_credentials(
            &index,
            Credentials::basic(Some("user".into()), Some("new".into())),
        );
        let changed_password = cache.generation();
        assert_ne!(authenticated, changed_password);

        // The exact package URL still has the old password. Storing it again
        // changes the fallback for other URLs in the same realm.
        cache.store_credentials(&package, credentials);
        assert_ne!(changed_password, cache.generation());
        Ok(())
    }

    #[test]
    fn test_url_with_credentials() {
        let username = Username::new(Some(String::from("username")));
        let password = Password::new(String::from("password"));
        let credentials = Arc::new(Authentication::from(Credentials::Basic {
            username: username.clone(),
            password: Some(password),
        }));
        let cache = CredentialsCache::default();
        // Insert with URL with credentials and get with redacted URL.
        let url = SafeUrl::parse("https://username:password@example.com/foobar").unwrap();
        cache.insert(&url, credentials.clone());
        assert_eq!(cache.get_url(&url, &username), Some(credentials.clone()));
        // Insert with redacted URL and get with URL with credentials.
        let url = SafeUrl::parse("https://username:password@second-example.com/foobar").unwrap();
        cache.insert(&url, credentials.clone());
        assert_eq!(cache.get_url(&url, &username), Some(credentials.clone()));
    }
}

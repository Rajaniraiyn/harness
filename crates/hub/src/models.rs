//! Which models there are: the providers, and what each says it offers.

use std::sync::Arc;
use std::task::{Context, Poll, ready};
use std::time::Duration;

use llm::{Error, Provider};

use crate::host::{failed, send};

/// Pages of a model list worth reading.
const MAX_PAGES: usize = 20;
/// The largest page.
const MAX_PAGE: u64 = 4 << 20;
/// How long a provider may take to list its models.
const LIST_TIMEOUT: Duration = Duration::from_secs(20);

/// A model on offer and who offers it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Offer {
    /// Index into the providers.
    provider: usize,
    model: llm::Model,
}

/// What a round of discovery found: models, and what went wrong.
type Found = (Vec<Offer>, Vec<String>);

/// The providers and the models on offer.
pub(crate) struct Models {
    providers: Vec<Arc<Provider>>,
    offers: Vec<Offer>,
    /// They were asked for.
    pub(crate) asked: bool,
    listing: Option<os::BoxFuture<'static, Found>>,
}

impl Models {
    pub(crate) fn new(providers: Vec<Arc<Provider>>) -> Self {
        Self {
            providers,
            offers: Vec::new(),
            asked: false,
            listing: None,
        }
    }

    pub(crate) fn providers(&self) -> &[Arc<Provider>] {
        &self.providers
    }

    /// Whom to ask for `name`: a model known to be on offer, else the
    /// provider it is prefixed with, else the one it sounds like, else the
    /// `current` one.
    pub(crate) fn resolve(
        &self,
        name: &str,
        current: Option<&Arc<Provider>>,
    ) -> Option<(Arc<Provider>, llm::Model)> {
        let current = current.and_then(|at| self.providers.iter().position(|p| Arc::ptr_eq(p, at)));
        let offers = self.offers.iter();
        let known = offers.filter(|o| {
            o.model.id == name
                || name.split_once('/').is_some_and(|(provider, id)| {
                    provider == self.providers[o.provider].name && id == o.model.id
                })
        });
        // Several may offer it: the current one first.
        if let Some(o) = known.min_by_key(|o| (Some(o.provider) != current, o.provider)) {
            return Some(self.filled(o.provider, o.model.clone()));
        }
        let sounds = |p: &Arc<Provider>| p.serves(name);
        let prefixed = name.split_once('/').and_then(|(provider, id)| {
            let at = self.providers.iter().position(|p| p.name == provider)?;
            Some((at, id))
        });
        let (provider, id) = prefixed.or_else(|| {
            let at = (current.filter(|&i| sounds(&self.providers[i])))
                .or_else(|| self.providers.iter().position(sounds))
                .or(current)
                .or_else(|| (!self.providers.is_empty()).then_some(0))?;
            Some((at, name))
        })?;
        let model = llm::Model {
            id: id.to_owned(),
            ..llm::Model::default()
        };
        Some(self.filled(provider, model))
    }

    /// With what is known of `model` besides.
    fn filled(&self, provider: usize, mut model: llm::Model) -> (Arc<Provider>, llm::Model) {
        let provider = Arc::clone(&self.providers[provider]);
        provider.fill(&mut model);
        (provider, model)
    }

    /// `provider/id`.
    fn full(&self, offer: &Offer) -> String {
        format!("{}/{}", self.providers[offer.provider].name, offer.model.id)
    }

    /// Every model on offer.
    pub(crate) fn offers(&self) -> Vec<proto::Choice> {
        let offer = |o: &Offer| {
            let id = self.full(o);
            proto::Choice::new(&*id, &*id).detail(&*o.model.name)
        };
        self.offers.iter().map(offer).collect()
    }

    /// Ask every provider for its models, at once, unless that is known or
    /// under way. Whether an answer is on its way.
    pub(crate) fn discover(&mut self, client: &net::Client) -> bool {
        self.asked = true;
        if self.offers.is_empty() && self.listing.is_none() {
            let lists = self.providers.iter().cloned().enumerate();
            let lists: Vec<_> = lists
                .map(|(i, p)| rt::spawn(list(client.clone(), i, p)))
                .collect();
            self.listing = Some(Box::pin(async move {
                let mut found = Found::default();
                for list in lists {
                    let (models, error) = list.await;
                    found.0.extend(models);
                    found.1.extend(error);
                }
                found
            }));
        }
        self.listing.is_some()
    }

    /// The models are known; or, with what went wrong, some are not.
    pub(crate) fn poll(&mut self, cx: &mut Context<'_>) -> Poll<Vec<String>> {
        let Some(listing) = &mut self.listing else {
            return Poll::Pending;
        };
        let (offers, errors) = ready!(listing.as_mut().poll(cx));
        self.listing = None;
        self.offers = offers;
        Poll::Ready(errors)
    }
}

/// All pages of `provider`'s models, and why some are missing.
async fn list(
    client: net::Client,
    index: usize,
    provider: Arc<Provider>,
) -> (Vec<Offer>, Option<String>) {
    let mut offers = Vec::new();
    let pages = async {
        let mut after = None;
        for _ in 0..MAX_PAGES {
            let response = send(&client, provider.models(after.as_deref())).await?;
            let status = response.status;
            let body = response.bytes_limited(MAX_PAGE).await.map_err(failed)?;
            if !status.is_success() {
                return Err(Error::status(status.as_u16(), None, &body));
            }
            let page = provider.model_page(&body)?;
            offers.extend(page.models.into_iter().map(|model| Offer {
                provider: index,
                model,
            }));
            after = page.next;
            if after.is_none() {
                break;
            }
        }
        Ok(())
    };
    let error = match rt::timeout(LIST_TIMEOUT, pages).await {
        Ok(Ok(())) => None,
        Ok(Err(e)) => Some(e.message),
        Err(_) => Some("no answer".to_owned()),
    };
    (offers, error.map(|e| format!("{}: {e}", provider.name)))
}

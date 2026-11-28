use crate::proxy::pool::PoolError;

// The client a call sends with: the caller's own or one the source built for it
pub enum Selected<'client, Client> {
    Supplied(&'client Client),
    Created(Client),
}

impl<'client, Client> Selected<'client, Client> {
    pub fn choose<Build>(supplied: Option<&'client Client>, build: Build) -> Result<Self, PoolError>
    where
        Build: FnOnce() -> Result<Client, PoolError>,
    {
        supplied.map_or_else(
            || build().map(Self::Created),
            |client| Ok(Self::Supplied(client)),
        )
    }

    pub const fn get(&self) -> &Client {
        match self {
            Self::Supplied(client) => client,
            Self::Created(client) => client,
        }
    }
}

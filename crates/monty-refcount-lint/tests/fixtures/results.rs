#[derive(Debug)]
pub struct Owner(pub String);

pub mod dep {
    #[derive(Debug)]
    pub struct Error(pub String);
}

pub mod other {
    #[derive(Debug)]
    pub struct Error(pub String);
}

pub fn owned_error(make: fn() -> Result<Owner, Owner>) -> Owner {
    make().unwrap()
}
pub fn primitive_error(make: fn() -> Result<Owner, u8>) -> Owner {
    make().expect("ok")
}
pub fn unknown_error(make: fn() -> Result<Owner, other::Error>) -> Owner {
    make().unwrap()
}

pub fn audited_error(make: fn() -> Result<Owner, dep::Error>) -> Option<Owner> {
    make().ok()
}
pub fn different_error(make: fn() -> Result<Owner, other::Error>) -> Option<Owner> {
    make().ok()
}

pub fn map_error(make: fn() -> Result<Owner, dep::Error>) -> Result<Owner, ()> {
    make().map_err(drop::<dep::Error>)
}

pub fn lose_success(make: fn() -> Result<Owner, dep::Error>) {
    let _owner = make().expect("ok");
}

pub fn discard_opaque_arm(make: fn() -> Result<Owner, other::Error>) -> Option<Owner> {
    match make() {
        Ok(owner) => Some(owner),
        Err(_) => None,
    }
}

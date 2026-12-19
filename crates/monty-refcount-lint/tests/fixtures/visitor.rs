pub struct Owner(pub String);
impl Owner {
    const EMPTY: Self = Self(String::new());
}

pub struct Visitor {
    pub existing: Owner,
    pub from_map: bool,
}

pub trait MapAccess<'de> {
    fn next_value<T>(&mut self) -> Result<T, ()>;
    fn opaque<T>(&mut self) -> Result<T, ()>;
}

pub fn visit_map<__A: MapAccess<'static>>(visitor: Visitor, mut map: __A) {
    let _result = if visitor.from_map {
        map.next_value::<Owner>()
    } else {
        Ok(Owner::EMPTY)
    };
}

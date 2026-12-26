type Getter<T> = dyn for<'a> Fn(&Ctx<'a, Call>) -> Result<T> + Send + Sync;
type Setter<T> = dyn for<'a> Fn(&Ctx<'a, Call>, T) -> Result<()> + Send + Sync;

/// Provider-side implementation of a computed property.
pub struct Accessor<T> {
    get: Box<Getter<T>>,
    set: Option<Box<Setter<T>>>,
}
impl<T> Accessor<T> {
    pub fn new(get: impl for<'a> Fn(&Ctx<'a, Call>) -> Result<T> + Send + Sync + 'static) -> Self {
        Self {
            get: Box::new(get),
            set: None,
        }
    }
    pub fn with_set(
        mut self,
        set: impl for<'a> Fn(&Ctx<'a, Call>, T) -> Result<()> + Send + Sync + 'static,
    ) -> Self {
        self.set = Some(Box::new(set));
        self
    }
    fn check(self, writable: bool) -> Result<Self> {
        self.check_setter(writable)?;
        Ok(self)
    }
    fn check_setter(&self, writable: bool) -> Result<()> {
        if self.set.is_some() != writable {
            return Err("accessor setter and declared write access differ".into());
        }
        Ok(())
    }
}

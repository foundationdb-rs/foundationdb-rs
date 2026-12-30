//! Store temperatures as keys so a forward range scan reads them from coldest to hottest.

use std::io;

use foundationdb::directory::{Directory, DirectoryLayer};
use foundationdb::tuple::{
    Custom, CustomTuplePack, CustomTupleType, CustomTupleUnpack, PackResult, TupleDepth, TuplePack,
    TupleUnpack, VersionstampOffset,
};
use foundationdb::{Database, FdbBindingError, RangeOption};
use futures::TryStreamExt;

struct Temperature(i16);

impl CustomTupleType for Temperature {
    const CODE: u8 = 0x40;
}

impl CustomTuplePack for Temperature {
    fn pack_payload<W: io::Write>(
        &self,
        w: &mut W,
        tuple_depth: TupleDepth,
    ) -> io::Result<VersionstampOffset> {
        // Custom writes the type code. The tuple layer's integer encoding preserves
        // numeric order even across zero.
        self.0.pack(w, tuple_depth)
    }
}

impl<'de> CustomTupleUnpack<'de> for Temperature {
    fn unpack_payload(input: &'de [u8], tuple_depth: TupleDepth) -> PackResult<(&'de [u8], Self)> {
        let (rest, celsius) = i16::unpack(input, tuple_depth)?;
        Ok((rest, Temperature(celsius)))
    }
}

#[tokio::main]
async fn main() -> Result<(), FdbBindingError> {
    let db = Database::default()?;
    let readings = db
        .run(|trx, _| async move {
            // Other applications can assign a different meaning to 0x40. The directory
            // layer checks the layer name when reopening an existing directory.
            let path = ["custom-tuple-type-example".to_owned()];
            let directory = DirectoryLayer::default()
                .create_or_open(&trx, &path, None, Some(b"temperature-v1"))
                .await?;
            let readings = directory.subspace(&"celsius")?;
            for celsius in [35, -10, 20, 0] {
                trx.set(&readings.pack(&Custom(Temperature(celsius))), &[]);
            }
            Ok::<_, FdbBindingError>(readings)
        })
        .await?;

    let readings = &readings;
    let temperatures = db
        .run(|trx, _| async move {
            let mut rows = trx.get_ranges_keyvalues(RangeOption::from(readings.range()), false);
            let mut temperatures = Vec::new();
            while let Some(row) = rows.try_next().await? {
                let Custom(Temperature(celsius)) = readings
                    .unpack(row.key())
                    .map_err(FdbBindingError::PackError)?;
                temperatures.push(celsius);
            }
            Ok::<_, FdbBindingError>(temperatures)
        })
        .await?;

    assert_eq!(temperatures, [-10, 0, 20, 35]);
    for celsius in temperatures {
        println!("{celsius}°C");
    }
    Ok(())
}

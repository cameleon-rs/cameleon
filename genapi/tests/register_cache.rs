/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use cameleon_genapi::{builder::GenApiBuilder, prelude::*, store::NodeStore, Device};

const XML: &str = r#"
<RegisterDescription ModelName="Model" VendorName="Vendor" StandardNameSpace="None"
    SchemaMajorVersion="1" SchemaMinorVersion="1" SchemaSubMinorVersion="0"
    MajorVersion="1" MinorVersion="0" SubMinorVersion="0"
    ProductGuid="01234567-0123-0123-0123-0123456789ab"
    VersionGuid="76543210-3210-3210-3210-ba9876543210"
    xmlns="http://www.genicam.org/GenApi/Version_1_0">
    <Category Name="Root"><pFeature>Binning</pFeature><pFeature>OffsetX</pFeature></Category>
    <Port Name="Device"/>
    <IntReg Name="Binning">
        <Address>0x10</Address><Length>1</Length><AccessMode>RW</AccessMode>
        <pPort>Device</pPort><Cachable>WriteAround</Cachable>
    </IntReg>
    <StructReg>
        <Address>0x100</Address><Length>2</Length><AccessMode>RW</AccessMode>
        <pPort>Device</pPort><pInvalidator>Binning</pInvalidator>
        <Endianess>LittleEndian</Endianess>
        <StructEntry Name="OffsetX"><LSB>0</LSB><MSB>7</MSB></StructEntry>
        <StructEntry Name="OffsetY"><LSB>8</LSB><MSB>15</MSB></StructEntry>
    </StructReg>
</RegisterDescription>"#;

type DeviceResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

struct Camera {
    binning: u8,
    offsets: [u8; 2],
}

impl Device for Camera {
    fn read_mem(&mut self, address: i64, buf: &mut [u8]) -> DeviceResult {
        match address {
            0x10 => buf[0] = self.binning,
            0x100 => buf.copy_from_slice(&self.offsets),
            _ => panic!("unexpected address {}", address),
        }
        Ok(())
    }

    fn write_mem(&mut self, address: i64, buf: &[u8]) -> DeviceResult {
        match address {
            0x10 => {
                self.binning = buf[0];
                // The device adjusts both offsets when binning changes.
                self.offsets = [0, 8];
            }
            0x100 => self.offsets.copy_from_slice(buf),
            _ => panic!("unexpected address {}", address),
        }
        Ok(())
    }
}

#[test]
fn reconfiguring_offset_after_binning_preserves_the_new_y_offset() {
    for raw in [false, true] {
        let builder: GenApiBuilder = GenApiBuilder::default();
        let (_, store, mut cx) = builder.build(&XML).unwrap();
        let mut device = Camera {
            binning: 1,
            offsets: [4, 16],
        };
        let binning = store.id_by_name("Binning").unwrap();
        let x = store
            .id_by_name("OffsetX")
            .unwrap()
            .expect_iinteger_kind(&store)
            .unwrap();

        assert_eq!(x.value(&mut device, &store, &mut cx).unwrap(), 4);
        if raw {
            binning
                .expect_iregister_kind(&store)
                .unwrap()
                .write(&[2], &mut device, &store, &mut cx)
                .unwrap();
        } else {
            binning
                .expect_iinteger_kind(&store)
                .unwrap()
                .set_value(2, &mut device, &store, &mut cx)
                .unwrap();
        }
        x.set_value(6, &mut device, &store, &mut cx).unwrap();
        assert_eq!(device.offsets, [6, 8], "raw register access = {raw}");
    }
}

#[test]
fn invalidating_one_field_refreshes_the_word_cached_by_its_sibling() {
    // Only Y is affected by binning. X still caches the whole register.
    let xml = XML
        .replace("<pInvalidator>Binning</pInvalidator>", "")
        .replace(
            r#"<StructEntry Name="OffsetY">"#,
            r#"<StructEntry Name="OffsetY"><pInvalidator>Binning</pInvalidator>"#,
        );
    let builder: GenApiBuilder = GenApiBuilder::default();
    let (_, store, mut cx) = builder.build(&xml).unwrap();
    let mut device = Camera {
        binning: 1,
        offsets: [0, 16],
    };
    let x = store
        .id_by_name("OffsetX")
        .unwrap()
        .expect_iinteger_kind(&store)
        .unwrap();
    let binning = store
        .id_by_name("Binning")
        .unwrap()
        .expect_iinteger_kind(&store)
        .unwrap();
    assert_eq!(x.value(&mut device, &store, &mut cx).unwrap(), 0);
    binning.set_value(2, &mut device, &store, &mut cx).unwrap();
    assert_eq!(device.offsets, [0, 8]);
    x.set_value(6, &mut device, &store, &mut cx).unwrap();
    assert_eq!(device.offsets, [6, 8]);
}

#[test]
fn writing_a_sibling_preserves_the_other_updated_field() {
    let builder: GenApiBuilder = GenApiBuilder::default();
    let (_, store, mut cx) = builder.build(&XML).unwrap();
    let mut device = Camera {
        binning: 1,
        offsets: [4, 16],
    };
    let x = store
        .id_by_name("OffsetX")
        .unwrap()
        .expect_iinteger_kind(&store)
        .unwrap();
    let y = store
        .id_by_name("OffsetY")
        .unwrap()
        .expect_iinteger_kind(&store)
        .unwrap();
    assert_eq!(y.value(&mut device, &store, &mut cx).unwrap(), 16);
    x.set_value(6, &mut device, &store, &mut cx).unwrap();
    y.set_value(8, &mut device, &store, &mut cx).unwrap();
    assert_eq!(device.offsets, [6, 8]);
}

#[test]
fn write_around_discards_the_previous_read() {
    let builder: GenApiBuilder = GenApiBuilder::default();
    let (_, store, mut cx) = builder.build(&XML).unwrap();
    let mut device = Camera {
        binning: 1,
        offsets: [4, 16],
    };
    let binning = store
        .id_by_name("Binning")
        .unwrap()
        .expect_iinteger_kind(&store)
        .unwrap();
    assert_eq!(binning.value(&mut device, &store, &mut cx).unwrap(), 1);
    binning.set_value(2, &mut device, &store, &mut cx).unwrap();
    device.binning = 3;
    assert_eq!(binning.value(&mut device, &store, &mut cx).unwrap(), 3);
}

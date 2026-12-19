/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use cameleon_genapi::{builder::GenApiBuilder, prelude::*, store::NodeStore, Device, GenApiError};

type DeviceResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

#[derive(Default)]
struct TestDevice {
    length: u8,
    reads: Vec<i64>,
    writes: Vec<i64>,
}

impl Device for TestDevice {
    fn read_mem(&mut self, address: i64, buf: &mut [u8]) -> DeviceResult {
        self.reads.push(address);
        if address == 0x80 {
            buf[0] = self.length;
        }
        Ok(())
    }

    fn write_mem(&mut self, address: i64, _: &[u8]) -> DeviceResult {
        self.writes.push(address);
        Ok(())
    }
}

const XML: &str = r#"
<RegisterDescription ModelName="Model" VendorName="Vendor" StandardNameSpace="None"
    SchemaMajorVersion="1" SchemaMinorVersion="1" SchemaSubMinorVersion="0"
    MajorVersion="1" MinorVersion="0" SubMinorVersion="0"
    ProductGuid="01234567-0123-0123-0123-0123456789ab"
    VersionGuid="76543210-3210-3210-3210-ba9876543210"
    xmlns="http://www.genicam.org/GenApi/Version_1_0">
    <Category Name="Root"><pFeature>Data</pFeature></Category>
    <Port Name="Device"/>
    <Integer Name="Index"><Value>3</Value></Integer>
    <Integer Name="Stride"><Value>12</Value></Integer>
    <IntReg Name="Size">
        <Address>0x80</Address><Length>1</Length><pPort>Device</pPort>
        <Cachable>NoCache</Cachable>
    </IntReg>
    <IntReg Name="Data">
        <Address>0xa48c</Address><pIndex>Index</pIndex>
        <Length>4</Length><AccessMode>RW</AccessMode><pPort>Device</pPort>
    </IntReg>
    <Register Name="Explicit">
        <Address>0xa48c</Address><pIndex Offset="144">Index</pIndex>
        <pIndex pOffset="Stride">Index</pIndex>
        <pLength>Size</pLength><pPort>Device</pPort>
    </Register>
    <Register Name="Dynamic">
        <Address>0xa48c</Address><pIndex>Index</pIndex><pIndex>Index</pIndex>
        <pLength>Size</pLength><AccessMode>RW</AccessMode><pPort>Device</pPort>
    </Register>
</RegisterDescription>"#;

#[test]
fn omitted_offset_uses_register_length_for_reads_and_writes() {
    let builder: GenApiBuilder = GenApiBuilder::default();
    let (_, store, mut cx) = builder.build(&XML).unwrap();
    let mut device = TestDevice::default();
    let node = store.id_by_name("Data").unwrap();
    let reg = node.expect_iregister_kind(&store).unwrap();
    let expected = 0xa48c + 3 * 4;
    assert_eq!(reg.address(&mut device, &store, &mut cx).unwrap(), expected);
    let integer = node.expect_iinteger_kind(&store).unwrap();
    integer.value(&mut device, &store, &mut cx).unwrap();
    integer.set_value(42, &mut device, &store, &mut cx).unwrap();
    assert_eq!(device.reads, [expected]);
    assert_eq!(device.writes, [expected]);
}

#[test]
fn overflowing_index_cannot_write_to_a_wrapped_address() {
    // The first index overflows when multiplied by the register length.
    // The second fits until the base address is added.
    for index in [i64::MAX / 4 + 1, i64::MAX / 4] {
        let xml = XML.replace("<Value>3</Value>", &format!("<Value>{index}</Value>"));
        let builder: GenApiBuilder = GenApiBuilder::default();
        let (_, store, mut cx) = builder.build(&xml).unwrap();
        let mut device = TestDevice::default();
        let reg = store
            .id_by_name("Data")
            .unwrap()
            .expect_iregister_kind(&store)
            .unwrap();
        assert!(matches!(
            reg.write(&[0; 4], &mut device, &store, &mut cx),
            Err(GenApiError::InvalidData(_))
        ));
        assert!(device.writes.is_empty());
    }
}

#[test]
fn explicit_offsets_do_not_require_a_length_read() {
    let builder: GenApiBuilder = GenApiBuilder::default();
    let (_, store, mut cx) = builder.build(&XML).unwrap();
    let mut device = TestDevice::default();
    let reg = store
        .id_by_name("Explicit")
        .unwrap()
        .expect_iregister_kind(&store)
        .unwrap();
    assert_eq!(
        reg.address(&mut device, &store, &mut cx).unwrap(),
        0xa48c + 3 * (144 + 12)
    );
    assert!(device.reads.is_empty());
}

#[test]
fn dynamic_length_is_resolved_once_per_access_for_all_indices() {
    let builder: GenApiBuilder = GenApiBuilder::default();
    let (_, store, mut cx) = builder.build(&XML).unwrap();
    let mut device = TestDevice {
        length: 2,
        ..TestDevice::default()
    };
    let reg = store
        .id_by_name("Dynamic")
        .unwrap()
        .expect_iregister_kind(&store)
        .unwrap();
    assert_eq!(
        reg.address(&mut device, &store, &mut cx).unwrap(),
        0xa48c + 2 * 3 * 2
    );
    assert_eq!(device.reads, [0x80]);
    device.reads.clear();
    reg.read(&mut [0; 2], &mut device, &store, &mut cx).unwrap();
    assert_eq!(device.reads, [0x80, 0xa48c + 2 * 3 * 2]);
    device.length = 4;
    reg.write(&[0; 4], &mut device, &store, &mut cx).unwrap();
    assert_eq!(device.reads, [0x80, 0xa48c + 2 * 3 * 2, 0x80]);
    assert_eq!(device.writes, [0xa48c + 2 * 3 * 4]);
}

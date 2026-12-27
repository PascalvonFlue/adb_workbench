use serde::Serialize;

use super::error::AdbError;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AdbDevice {
    pub serial: String,
    pub state: String,
    pub product: Option<String>,
    pub model: Option<String>,
    pub device: Option<String>,
    pub transport_id: Option<u32>,
    pub usb: Option<String>,
}

pub fn parse_device_payload(payload: &[u8]) -> Result<Vec<AdbDevice>, AdbError> {
    let payload = std::str::from_utf8(payload)
        .map_err(|_| AdbError::InvalidResponse("Invalid device payload encoding".into()))?;

    parse_device_lines(payload.lines())
}

fn parse_device_lines<'a>(
    lines: impl Iterator<Item = &'a str>,
) -> Result<Vec<AdbDevice>, AdbError> {
    let mut devices = Vec::new();

    for line in lines {
        let line = line.trim();

        if line.is_empty() {
            continue;
        }

        devices.push(parse_device_line(line)?);
    }

    Ok(devices)
}

fn parse_device_line(line: &str) -> Result<AdbDevice, AdbError> {
    let mut parts = line.split_whitespace().peekable();

    let serial = parts
        .next()
        .ok_or_else(|| AdbError::InvalidResponse("Missing device serial".into()))?;

    let state = parts
        .next()
        .ok_or_else(|| AdbError::InvalidResponse("Missing device state".into()))?;

    let state = if state == "no" && parts.peek() == Some(&"permissions") {
        parts.next();
        "no permissions"
    } else {
        state
    };

    let mut device = AdbDevice {
        serial: serial.to_string(),
        state: state.to_string(),
        product: None,
        model: None,
        device: None,
        transport_id: None,
        usb: None,
    };

    for part in parts {
        let Some((key, value)) = part.split_once(':') else {
            continue;
        };

        match key {
            "product" => device.product = Some(value.into()),
            "model" => device.model = Some(value.into()),
            "device" => device.device = Some(value.into()),
            "usb" => device.usb = Some(value.into()),
            "transport_id" => {
                device.transport_id = value.parse().ok();
            }
            _ => {}
        }
    }

    Ok(device)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_network_device() {
        let stdout = concat!(
            "192.0.2.10:37314\tdevice ",
            "product:gta3xlwifixx ",
            "model:SM_T510 ",
            "device:gta3xlwifi ",
            "transport_id:1\n",
        );

        let devices = parse_device_payload(stdout.as_bytes()).unwrap();

        assert_eq!(devices.len(), 1);

        let device = &devices[0];

        assert_eq!(device.serial, "192.0.2.10:37314");
        assert_eq!(device.state, "device");
        assert_eq!(device.model.as_deref(), Some("SM_T510"));
        assert_eq!(device.transport_id, Some(1));
        assert!(device.usb.is_none());
    }

    #[test]
    fn parses_usb_device() {
        let stdout = concat!(
            "TEST123\tdevice usb:1-2 ",
            "model:TestDevice transport_id:2\n",
        );

        let devices = parse_device_payload(stdout.as_bytes()).unwrap();

        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].usb.as_deref(), Some("1-2"));
    }

    #[test]
    fn parses_unauthorized_device() {
        let stdout = "TEST123\tunauthorized transport_id:3\n";

        let devices = parse_device_payload(stdout.as_bytes()).unwrap();

        assert_eq!(devices[0].state, "unauthorized");
        assert!(devices[0].model.is_none());
    }

    #[test]
    fn parses_offline_device() {
        let stdout = "TEST123\toffline transport_id:4\n";

        let devices = parse_device_payload(stdout.as_bytes()).unwrap();

        assert_eq!(devices[0].state, "offline");
    }

    #[test]
    fn parses_empty_device_list() {
        let devices = parse_device_payload(b"\n").unwrap();

        assert!(devices.is_empty());
    }

    #[test]
    fn parses_multiple_devices() {
        let stdout = concat!(
            "TEST123\tdevice transport_id:1\n",
            "TEST456\toffline transport_id:2\n",
        );

        let devices = parse_device_payload(stdout.as_bytes()).unwrap();

        assert_eq!(devices.len(), 2);
    }

    #[test]
    fn parses_tracking_payload() {
        let payload = b"192.0.2.10:5555 device \
            product:test_product \
            model:Test_Device \
            device:test_device \
            transport_id:1\n";

        let devices = parse_device_payload(payload).unwrap();

        assert_eq!(devices.len(), 1);

        let device = &devices[0];

        assert_eq!(device.serial, "192.0.2.10:5555");
        assert_eq!(device.state, "device");
        assert_eq!(device.model.as_deref(), Some("Test_Device"));
        assert_eq!(device.transport_id, Some(1));
    }

    #[test]
    fn parses_empty_tracking_payload() {
        let devices = parse_device_payload(b"").unwrap();

        assert!(devices.is_empty());
    }

    #[test]
    fn parses_multiple_tracked_devices() {
        let payload = concat!(
            "USB123 device usb:1-2 transport_id:1\n",
            "192.0.2.10:5555 offline transport_id:2\n"
        );

        let devices = parse_device_payload(payload.as_bytes()).unwrap();

        assert_eq!(devices.len(), 2);
        assert_eq!(devices[0].state, "device");
        assert_eq!(devices[1].state, "offline");
    }

    #[test]
    fn rejects_invalid_payload_encoding() {
        let payload = [0xff, 0xfe, 0xfd];

        assert!(matches!(
            parse_device_payload(&payload),
            Err(AdbError::InvalidResponse(_))
        ));
    }

    #[test]
    fn rejects_device_without_state() {
        assert!(matches!(
            parse_device_payload(b"USB123\n"),
            Err(AdbError::InvalidResponse(_))
        ));
    }

    #[test]
    fn parses_no_permissions_state() {
        let devices = parse_device_payload(b"USB123 no permissions\n").unwrap();

        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].state, "no permissions");
    }

    #[test]
    fn ignores_unknown_device_attributes() {
        let devices =
            parse_device_payload(b"USB123 device unknown:value transport_id:3\n").unwrap();

        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].transport_id, Some(3));
    }
}

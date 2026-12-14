# /// script
# requires-python = ">=3.11"
# dependencies = ["bumble[android]==0.0.236"]
# ///
"""Run with 'uv run heart_rate.py' after starting an Android AVD with Netsim."""
import asyncio
import sys

from bumble import hci
from bumble.device import Device
from bumble.profiles.battery_service import BatteryService
from bumble.profiles.heart_rate_service import HeartRateService
from bumble.transport import open_transport


async def main():
    async with await open_transport("android-netsim:name=Bluey-HRM") as transport:
        address = hci.Address("F0:12:34:56:78:9A")
        device = Device.with_hci("Bluey HRM", address, transport.source, transport.sink)
        heart = HeartRateService(
            lambda conn: HeartRateService.HeartRateMeasurement(72),
            HeartRateService.BodySensorLocation.CHEST,
        )
        device.add_service(heart)
        device.add_service(BatteryService(lambda conn: 87))

        await device.power_on()
        # LE flags, complete 16-bit UUID list (Heart Rate, Battery), local name.
        await device.start_advertising(
            advertising_data=bytes.fromhex("02010605030d180f180a09") + b"Bluey HRM",
            auto_restart=False,
        )
        # The runner keeps stdin open for the lifetime of the fixture. EOF also
        # shuts it down if the test fails. Press Enter when running by hand.
        print("Advertising Bluey HRM", flush=True)
        stop = asyncio.create_task(asyncio.to_thread(sys.stdin.readline))
        try:
            while True:
                done, _ = await asyncio.wait([stop], timeout=1)
                if done:
                    break
                await device.notify_subscribers(heart.heart_rate_measurement_characteristic)
        finally:
            for conn in list(device.connections.values()):
                await conn.disconnect()
            await device.stop_advertising()
            await device.power_off()


if __name__ == "__main__":
    asyncio.run(main())

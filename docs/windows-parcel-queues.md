# Parcel labels on Windows

## Connect a printer

1. Choose the correct default paper and resolution in Windows printer preferences. For a label roll, check that the printable area can hold the square label. Portrait A4 and A3 are also supported.
2. In Bridge, save the server address and a key with **Print labels on a desk printer**. Use HTTPS where available. With HTTP, only connect over a trusted network because the key travels unencrypted.
3. Open **Label printer → Windows parcel printers**. Select each queue you want to use. Unavailable queues show a reason. Virtual printers that open a file picker cannot run unattended.
4. Choose **Start parcel printers**. This setting persists when Bridge restarts. The tray menu can start or stop parcel printers without changing the Niimbot setting.
5. In BamDude, enable device labels and approve the new queue. Match the printer name and the last six characters of its ID. Select it in the parcel printing profile. A waiting printer with no jobs and a printer awaiting approval both receive the same empty reply from the server.

The printer driver supplies the paper, printable area and resolution. Thermal printers use 203 or 300 dpi. At 600 and 1200 dpi, each dot of a 300 dpi picture occupies exactly 2 × 2 or 4 × 4 dots. Bridge can trim a small blank border. It refuses a picture when trimming would cut into the image.

## If something changes

- **Media changed**. Refresh the list and check the Windows defaults. To keep a new format, choose **Pair again**. Approve the new ID in BamDude, move the printing profile and disable the old entry. Check outstanding jobs before removing a queue.
- **Printer missing**. Check the queue and its driver in Windows. Other selected queues continue independently.
- **Key refused** or **Device labels disabled**. Check the key and the server setting. A print-only station does not need permission to upload files.
- **Sending the result again**. Keep Bridge running. It retries delivery of the result up to ten times within ten minutes, including after a restart. It does not resend the print job. A final client error such as 404, 409 or 422 releases the queue immediately. Credential errors, 408 and 429 keep the retry window. Bridge removes its own unknown-outcome markers older than 28 days at startup.
- **Outcome unknown**. Check the paper, the Windows spooler and the dispatch note before requesting a new copy. A driver accepting a page does not prove a label came out.

Selecting a printer starts no test job. Once approved and running, it can receive any jobs already waiting for that queue.

# SSX SystemInfo

โปรแกรม Windows สำหรับดูสเปกเครื่องและหาว่าอุปกรณ์ไหนมีปัญหา กดปุ่มเดียวแล้วทดสอบทีละตัว พร้อมบอกว่าเจออะไรและควรทำอย่างไร เหมาะกับคนที่อยากเช็กเครื่องตัวเองหรือเครื่องมือสองโดยไม่ต้องลงหลายโปรแกรม

เป็นชุดเดียวกับ [SSX DiskInfo](https://github.com/STARSTEAM-X/SSX-DiskInfo) ซึ่งดูสุขภาพไดรฟ์โดยเฉพาะ

![หน้า Whole computer หลังทดสอบเสร็จ](assets/screenshot.png)

## Features

- ดูสเปก 8 หมวด: Processor, Memory, Graphics, Motherboard, Storage, Display, Network และ Windows
- ค่าสดของ CPU แรม และการ์ดจอ เช่น การใช้งาน ความเร็ว อุณหภูมิ และกำลังไฟ พร้อมกราฟ 1 นาที
- หาความผิดปกติจากบันทึกของ Windows ย้อนหลัง 30 วัน แล้วทดสอบอุปกรณ์จริงต่อ
- ทดสอบแรม แรมการ์ดจอ และรันเต็มกำลังแบบหยุดเองเมื่อร้อน
- วัดความเร็วไดรฟ์ด้วยรูปแบบ SEQ1M และ RND4K
- บันทึกทุกการทดสอบลง log และคัดลอกสเปกเป็นข้อความได้ โดยไม่มีชื่อเครื่อง IP และ MAC

ไม่ต้องใช้สิทธิ์แอดมินและไม่ติดตั้งไดรเวอร์ อ่านข้อมูลผ่าน Windows และไลบรารีที่มากับไดรเวอร์ของ NVIDIA และ AMD ถ้ามี

## Prerequisites

**ใช้งาน:** Windows แบบ x86-64 (ลองแล้วเฉพาะ Windows 11) ไม่ต้องติดตั้งอะไรเพิ่ม

**Build จาก source:**

- Rust 1.95 ขึ้นไป toolchain `stable-x86_64-pc-windows-msvc`
- Visual Studio Build Tools ที่มี C++ และ Windows SDK (`build.rs` ใช้ `rc.exe` ฝังไอคอน)

## Getting Started

ดาวน์โหลด [`ssx-systeminfo.exe`](https://github.com/STARSTEAM-X/SSX-SystemInfo/releases/latest/download/ssx-systeminfo.exe) จาก [Releases](https://github.com/STARSTEAM-X/SSX-SystemInfo/releases/latest) แล้วเปิดได้เลย Windows อาจเตือนว่าไม่รู้จักผู้พัฒนา เพราะไฟล์ยังไม่ได้เซ็นรับรอง

หรือ build เอง:

```powershell
git clone https://github.com/STARSTEAM-X/SSX-SystemInfo.git
cd SSX-SystemInfo
cargo run --release
```

ไฟล์โปรแกรมอยู่ที่ `target\release\ssx-systeminfo.exe` คัดลอกไฟล์เดียวไปเปิดเครื่องอื่นได้

## Usage

เปิดโปรแกรมแล้วกด **Test whole computer** โปรแกรมจะทดสอบอุปกรณ์ทีละตัวในราวหนึ่งนาที แล้วสรุปว่ามีกี่ตัวที่ควรดู กดที่อุปกรณ์เพื่อเปิดรายละเอียดและการทดสอบอื่น

| ปุ่ม | หมวด | ทำอะไร | เวลา |
|---|---|---|---|
| **Test** | ทุกหมวดยกเว้น Windows | หาความผิดปกติของอุปกรณ์นั้น | ไม่กี่วินาที |
| **Memtest** | Memory, Graphics | เขียนและอ่านแรมหลายรูปแบบซ้ำๆ | จนกว่าจะกด Stop |
| **Stress test** | Processor, Graphics | รันเต็มกำลังและตรวจผลคำนวณ | 1 นาทีถึง 1 ชั่วโมง |
| **Speed test** | Storage | วัดความเร็วอ่านและเขียน | ราว 1 นาที |
| **Full test** | Memory | เปิด Windows Memory Diagnostic | ต้องรีบูต |

ผลมีสี่ระดับ: `No problems found`, `No faults found, see the notes`, `Needs attention` และ `Fault found`

ปุ่ม **Open test log** เปิดไฟล์ `%LOCALAPPDATA%\SSX SystemInfo\tests.txt` ตัวอย่าง:

```
2026-12-27 17:24:08  START   Test, AMD Ryzen 7 7840HS w/ Radeon 780M Graphics
2026-12-27 17:24:13  RESULT  No problems found
2026-12-27 17:24:13          Good: All 16 threads calculated correctly for 5 seconds.
```

ถ้ามี `START` แต่ไม่มี `RESULT` แปลว่าโปรแกรมหรือเครื่องหยุดกลางคัน

### ข้อควรระวัง

- **Test** ของ Storage และ **Test whole computer** เขียนไฟล์ชั่วคราวไม่เกิน 1 GB ลงไดรฟ์ แล้วลบให้เอง
- **Speed test** เขียนรวมไม่เกิน 9 GB ต่อครั้ง ไม่ควรรันซ้ำบ่อยบน SSD
- **Stress test** ทำให้เครื่องร้อนและพัดลมดัง หยุดเองเมื่อถึงอุณหภูมิที่ตั้งไว้ (75 ถึง 100 °C) แต่ถ้าสถานะขึ้นว่า `no temperature sensor` จะหยุดเองเพราะร้อนไม่ได้
- **Full test** นำไปสู่การรีบูต เซฟงานก่อนกด
- หน้า Network แสดง IP และ MAC ส่วนหน้า Windows แสดงชื่อเครื่อง ดูก่อนแชร์ภาพหน้าจอ

## Project Structure

```
.
├── .cargo/              # ตั้งค่า build ให้รวม C runtime ไว้ใน exe
├── src/
│   ├── main.rs          # หน้าต่างโปรแกรมและคิวการทดสอบ
│   ├── info.rs          # อ่านสเปกจาก WMI, registry และ Win32
│   ├── sensors.rs       # ค่าสดของ CPU แรม และการ์ดจอ
│   ├── figures.rs       # ภาพของอุปกรณ์และกราฟ
│   ├── device_test.rs   # ปุ่ม Test และรายการการทดสอบทั้งหมด
│   ├── memtest.rs       # Memtest ของแรมและแรมการ์ดจอ
│   ├── stress.rs        # Stress test และเงื่อนไขหยุดเอง
│   ├── benchmark.rs     # Speed test ของไดรฟ์
│   └── log.rs           # บันทึกผลการทดสอบ
├── assets/              # ไอคอนและภาพหน้าจอ
├── build.rs             # ฝังไอคอนและชื่อโปรแกรมใน exe
└── Cargo.toml           # dependencies
```

## Testing

```powershell
cargo test
cargo clippy --all-targets
```

เทสต์ที่ใช้เครื่องจริงถูกปิดไว้ ต้องเรียกเอง สองตัวนี้อ่านอย่างเดียว:

```powershell
cargo test -- --ignored --nocapture real_computer real_sensors
```

`real_devices` รันการทดสอบจริงของทุกอุปกรณ์ จึง**เขียนข้อมูลลงไดรฟ์ทุกลูกและทำให้เครื่องร้อน** เลือกหมวดเดียวได้ด้วยตัวแปร `SECTION` ซึ่งใช้ชื่อหมวดในโปรแกรม:

```powershell
$env:SECTION = "Memory"
cargo test --release -- --ignored --nocapture --test-threads=1 real_devices
Remove-Item Env:SECTION
```

## Troubleshooting

- **`failed to remove file ... ssx-systeminfo.exe` ตอน build:** โปรแกรมเปิดอยู่ ปิดก่อนแล้ว build ใหม่
- **Speed test เขียนช้ากว่าครั้งก่อนมาก:** SSD อาจช้าลงชั่วคราวหลังเพิ่งเขียนข้อมูลเยอะ รอสักสองสามนาทีแล้ววัดใหม่

## Limitations

- พัฒนาและลองบนเครื่องเดียว: Windows 11, Ryzen 7 7840HS, RTX 4050 Laptop และ Radeon 780M
- ยังไม่ได้ลองกับ Windows 10, CPU หรือการ์ดจอ Intel และอุปกรณ์ที่เสียจริง
- ผล `No problems found` ไม่ได้รับประกันว่าอุปกรณ์ปกติ อาการที่เกิดนานๆ ครั้งอาจไม่เจอ
- อุณหภูมิ CPU อ่านได้เฉพาะรุ่นที่มีกราฟิก AMD ในตัว รุ่นอื่นแสดงอุณหภูมิจุดหนึ่งบนเมนบอร์ดแทน ถ้า Windows มีให้
- อ่านเซนเซอร์ตลอดเวลาที่เปิดโปรแกรม การ์ดจอแยกของโน้ตบุ๊กอาจไม่ได้พัก

## License

`TODO: เลือก license และเพิ่มไฟล์ LICENSE`

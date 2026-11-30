# Pico-429 硬件连线与电气设计手册

本手册说明 **Raspberry Pi Pico 2 (RP2350)** 与 ARINC 429 物理总线之间的引脚分配、外部收发器连接方案、分立比较器替代电路以及免芯片实验室环回自测接线。

---

## 一、 Pico 2 (RP2350) 40-Pin 排针引脚映射

本项目 12 通道 ARINC 429 收发系统（每通道 A / B 差分双线，共 24 个 GPIO）全部映射到标准 DIP-40 排针：

```text
                               Pico 2 (RP2350) 40-Pin 映射图
                                        ┌─── USB ───┐
 (CH0 Pin A)  GPIO 0   [Pin 1]  ───● │           │ ●─── [Pin 40] VBUS (5V 输入)
 (CH0 Pin B)  GPIO 1   [Pin 2]  ───● │           │ ●─── [Pin 39] VSYS (系统电源)
              GND      [Pin 3]  ───● │           │ ●─── [Pin 38] GND (系统地)
 (CH1 Pin A)  GPIO 2   [Pin 4]  ───● │           │ ●─── [Pin 37] 3V3_EN
 (CH1 Pin B)  GPIO 3   [Pin 5]  ───● │           │ ●─── [Pin 36] 3V3_OUT (3.3V 输出)
 (CH2 Pin A)  GPIO 4   [Pin 6]  ───● │           │ ●─── [Pin 35] ADC_VREF
 (CH2 Pin B)  GPIO 5   [Pin 7]  ───● │           │ ●─── [Pin 34] GPIO 28 (备用空闲)
              GND      [Pin 8]  ───● │           │ ●─── [Pin 33] AGND
 (CH3 Pin A)  GPIO 6   [Pin 9]  ───● │           │ ●─── [Pin 32] GPIO 27 (CH11 Pin B)
 (CH3 Pin B)  GPIO 7   [Pin 10] ───● │           │ ●─── [Pin 31] GPIO 26 (CH11 Pin A)
 (CH4 Pin A)  GPIO 8   [Pin 11] ───● │           │ ●─── [Pin 30] RUN (硬件复位，严禁接信号)
 (CH4 Pin B)  GPIO 9   [Pin 12] ───● │           │ ●─── [Pin 29] GPIO 22 (备用空闲)
              GND      [Pin 13] ───● │           │ ●─── [Pin 28] GND (系统地)
 (CH5 Pin A)  GPIO 10  [Pin 14] ───● │           │ ●─── [Pin 27] GPIO 21 (CH10 Pin B)
 (CH5 Pin B)  GPIO 11  [Pin 15] ───● │           │ ●─── [Pin 26] GPIO 20 (CH10 Pin A)
 (CH6 Pin A)  GPIO 12  [Pin 16] ───● │           │ ●─── [Pin 25] GPIO 19 (CH9 Pin B)
 (CH6 Pin B)  GPIO 13  [Pin 17] ───● │           │ ●─── [Pin 24] GPIO 18 (CH9 Pin A)
              GND      [Pin 18] ───● │           │ ●─── [Pin 23] GND (系统地)
 (CH7 Pin A)  GPIO 14  [Pin 19] ───● │           │ ●─── [Pin 22] GPIO 17 (CH8 Pin B)
 (CH7 Pin B)  GPIO 15  [Pin 20] ───● │           │ ●─── [Pin 21] GPIO 16 (CH8 Pin A)
                                        └───────────┘
```

> ⚠️ **接线安全规范**：
> 1. **Pin 30 (`RUN`) 为硬件复位脚**：严禁接信号线或短接到地。
> 2. **未引出引脚**：Pico 2 40-pin 排针未引出 `GP23`–`GP25`，因此 Channel 11 映射至 `GP26` (Pin 31) 与 `GP27` (Pin 32)。
> 3. **GPIO 耐压限制**：RP2350 IO 绝对最大耐压为 **3.6V**，**严禁将 ARINC 429 $\pm 10\text{V}$ 总线直接接到开发板引脚**。

---

## 二、 ARINC 429 物理电平与 BPRZ 编码

ARINC 429 使用 $78\,\Omega$ 屏蔽双绞线传输双极性归零码（BPRZ）：
- **逻辑 1**：前半周期 $V_A - V_B = +10\text{V} \pm 1.0\text{V}$，后半周期回到 $0\text{V}$
- **逻辑 0**：前半周期 $V_A - V_B = -10\text{V} \pm 1.0\text{V}$，后半周期回到 $0\text{V}$
- **Null（空闲/字间隙）**：$V_A - V_B = 0\text{V} \pm 0.5\text{V}$

在 MCU 侧，每一路均采用 **A/B 双线高有效 CMOS 逻辑**：`1` 为 `(A=1, B=0)`，`0` 为 `(A=0, B=1)`，Null 为 `(A=0, B=0)`。接收端若采样到 `(A=1, B=1)` (`0b11`) 会被 PIO 微码硬件拦截丢弃。

---

## 三、 专用工业收发芯片接线方案

### 1. 发送端驱动芯片 (Holt HI-8585 / HI-8586 / BD429)

```text
 Pico 2                                    Holt HI-8585                  ARINC 429 Bus
┌───────────┐                         ┌───────────────────┐            Line A (HI)
│ GP0 (Pin1)├─── TX_A ───────────────┤ 1 TXINA     AOUT 4 ├──────────── [A]
│ GP1 (Pin2)├─── TX_B ───────────────┤ 2 TXINB     BOUT 5 ├──────────── [B]
│           │                         │                   │            Line B (LO)
│       GND ├─── 共地 ────────────────┤ 3 GND        +12V 8 ├── +12V
└───────────┘                         │              -12V 7 ├── -12V
                                      │             +5V/VCC ├── +5V
                                      └───────────────────┘
```

- 选用 3.3V 逻辑兼容型号（如 HI-8584 / HI-8585-33）可直接连接 Pico 2 GPIO；
- 若输出端需外补阻抗匹配电阻，在 `AOUT`、`BOUT` 串联匹配至总阻抗 $78\,\Omega$。

### 2. 接收端接口芯片 (Holt HI-8588 / HI-8444)

```text
 ARINC 429 Bus                            Holt HI-8588                 Pico 2
  Line A (HI)                         ┌───────────────────┐          ┌───────────┐
 [A] ─────────────────────────────────┤ 1 RINA     TESTA 8│          │           │
 [B] ─────────────────────────────────┤ 2 RINB    ROUTA 7 ├─ RX_A ───┤ GP2 (Pin4)│
  Line B (LO)                         │           ROUTB 6 ├─ RX_B ───┤ GP3 (Pin5)│
                                      │ 3 GND       VCC 5 ├── +3.3V ─┤ 3V3 (Pin36)
                                      └───────────────────┘          │ GND (Pin3)│
                                                                     └───────────┘
```

`ROUTA`/`ROUTB` 与本固件 PIO 接收微码的极性完全一致（$+10\text{V}$ 对应 `ROUTA=1, ROUTB=0`，$-10\text{V}$ 对应 `ROUTA=0, ROUTB=1`，Null 对应 `0, 0`）。

---

## 四、 实验室分立高速比较器替代方案

无专用收发芯片时，可使用高速双路比较器（如 **LM319** / **TLV3502** / **LM393**）配合分压偏置网络，将 $\pm 10\text{V}$ 总线衰减至 $0\sim 3.3\text{V}$ 并设置 $\pm 3.0\text{V}$ 比较门限，输出经上拉至 `3V3` 后接入对应通道 `RX_A`、`RX_B`。

---

## 五、 免收发芯片 3.3V 环回自测接线 (BIT)

无外置芯片时，可在任意两路（例如默认 `CH0 -> CH1`）之间直接搭建 3.3V 逻辑电平环回：

```text
      发送端 (CH0)                                   接收端 (CH1)
  ┌───────────────────────┐                     ┌───────────────────────┐
  │  GP0 [Pin 1] (TX_A)   ├─── [ 220Ω 限流电阻 ] ───┤ GP2 [Pin 4] (RX_A)   │
  │  GP1 [Pin 2] (TX_B)   ├─── [ 220Ω 限流电阻 ] ───┤ GP3 [Pin 5] (RX_B)   │
  │  GND [Pin 3]          ├─── [ 直接共地 ] ───────┤ GND [Pin 8]           │
  └───────────────────────┘                     └───────────────────────┘
```

接线后运行以下命令即可完成 8 组基准向量及全速流式环回自检：

```bash
pico429 bit --tx CH0 --rx CH1 --count 1000
```

> 建议串接 $100\,\Omega \sim 330\,\Omega$ 限流电阻，防止误将两侧同时配置为输出时损坏 GPIO。

---

## 六、 12 通道与 PIO 硬件映射总表

每通道均可在软件运行时动态配置为 `TX`、`RX` 或 `Disabled`（`Disabled` 与 `Paused` 状态下全部强置高阻弱下拉）：

| 逻辑通道 | GPIO (Pin A / Pin B) | 物理排针 | PIO 状态机 |
| :---: | :---: | :---: | :---: |
| **CH0** | `GP0 / GP1` | Pin 1 / Pin 2 | `PIO0 / SM0` |
| **CH1** | `GP2 / GP3` | Pin 4 / Pin 5 | `PIO0 / SM1` |
| **CH2** | `GP4 / GP5` | Pin 6 / Pin 7 | `PIO0 / SM2` |
| **CH3** | `GP6 / GP7` | Pin 9 / Pin 10 | `PIO0 / SM3` |
| **CH4** | `GP8 / GP9` | Pin 11 / Pin 12 | `PIO1 / SM0` |
| **CH5** | `GP10 / GP11` | Pin 14 / Pin 15 | `PIO1 / SM1` |
| **CH6** | `GP12 / GP13` | Pin 16 / Pin 17 | `PIO1 / SM2` |
| **CH7** | `GP14 / GP15` | Pin 19 / Pin 20 | `PIO1 / SM3` |
| **CH8** | `GP16 / GP17` | Pin 21 / Pin 22 | `PIO2 / SM0` |
| **CH9** | `GP18 / GP19` | Pin 24 / Pin 25 | `PIO2 / SM1` |
| **CH10** | `GP20 / GP21` | Pin 26 / Pin 27 | `PIO2 / SM2` |
| **CH11** | `GP26 / GP27` | Pin 31 / Pin 32 | `PIO2 / SM3` |

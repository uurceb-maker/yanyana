# Yanyana

**İki Windows bilgisayarı tek masaüstü gibi kullanın.** Tek klavye ve fare, ortak pano, dosya aktarımı ve öbür ekrana kaydırılabilen canlı pencereler.

[English](README.md)

![Yanyana eşleştirme ekranı](docs/pairing-tr.png)

> **Deneme sürümü.** Şimdiye kadar yalnızca Windows 11 yüklü iki bilgisayarda denendi. Eksikleri olabilir, sorun görürseniz bildirin.

## Neler yapar?

- **Tek klavye ve fare.** İmleci ekranın kenarından geçirince öbür bilgisayardasınız. Hangi bilgisayarın klavyesi ve faresi olduğu fark etmez.
- **Canlı pencereler.** Pencereyi başlığından tutup öbür ekrana itin ve orada kullanmaya devam edin, sesi de gelir. Program kendi bilgisayarında çalışmayı sürdürür, yalnızca görüntüsü gider. Her yönde aynı anda 6 pencereye kadar geçirebilir ve boyutlandırabilirsiniz.
- **Ortak pano.** Bir bilgisayarda kopyaladığınız yazıyı veya dosyayı öbüründe yapıştırın.
- **Dosyalar.** Öbür bilgisayarın klasörlerini gezin, dosyaları sürükleyip bırakın.
- **Türkçe ve İngilizce.** Windows'un dilini izler.

## Başlarken

İki bilgisayar aynı yerel ağda olmalı.

1. `yanyana.exe` dosyasını iki bilgisayarda da kendine ait bir klasöre koyun. Ayarlar aynı klasöre yazılır.
2. Birinci bilgisayarda açın, öbür bilgisayarın hangi yanda olduğunu seçin ve **Kod göster**'e basın.
3. İkinci bilgisayarda açın, orada da yanı seçin, **Kodu gir**'e basıp birinci bilgisayardaki adı ve kodu yazın.
4. Birinci bilgisayarda **Bitir**'e basın. Windows güvenlik duvarını sorarsa özel ağlara izin verin.

Yanyana artık saatin yanında durur, simgesine tıklayınca açılır. Yeniden eşleştirmek için programı kapatın, iki bilgisayarda da `yanyana.ini` dosyasını silin ve baştan başlayın.

Bilgisayar adı bulunamazsa ad yerine birinci bilgisayarın IP adresini yazın.

Program imzalı değildir, bu yüzden Windows ilk açılışta uyarabilir.

## Kısayollar

| Tuşlar | Ne yapar? |
| --- | --- |
| `Ctrl+Alt+Home` | Fareyi kendi bilgisayarına geri getirir |
| `Ctrl+Alt+←` / `Ctrl+Alt+→` | Öbür bilgisayarı gösteren ok öndeki pencereyi oraya gönderir, ters yöndeki ok son pencereyi geri getirir |

## Güvenlik

- Bağlantı [Noise protokolüyle](https://noiseprotocol.org/) şifrelenir (`NNpsk0`, ChaCha20-Poly1305). Anahtar eşleştirme kodundan türetilir. Kod rastgeledir ve ağdan hiç gönderilmez.
- **Yalnızca size ait veya güvendiğiniz bilgisayarları eşleştirin.** Eşleşen bilgisayar öbüründe yazıp tıklayabilir; Masaüstü, İndirilenler, Belgeler ve D sürücüsündeki dosyaları okuyup yazabilir.
- `yanyana.ini` dosyasında anahtar vardır, kimseyle paylaşmayın.
- 24817 numaralı portu (TCP ve UDP) kullanır ve yerel ağ içindir. Bu portu internete açmayın.
- Kod bağımsız bir güvenlik incelemesinden geçmedi.

## Bilinen sınırlar

- Tam olarak iki bilgisayarı bağlar.
- Yönetici olarak çalışan pencereler, Yanyana da yönetici olarak çalışmıyorsa kontrol edilemez. Kilit ekranı da kontrol edilemez.
- Canlı pencereler için ekran kartında H.264 sıkıştırıcı gerekir.
- Öbür bilgisayarda kopyalanan dosyalar klasörlere ve masaüstüne yapışır. Sohbet programları ve tarayıcılar gibi bazı programlar kabul etmeyebilir, önce masaüstüne yapıştırın.
- Windows 10'da denenmedi.

## Derleme

[Rust](https://rustup.rs/)'ı MSVC araçlarıyla kurun, sonra:

```
cargo build --release
```

Program `target\release\yanyana.exe` olarak oluşur. Testler için `cargo test` yazın.

## Geliştiren

**Cebrail Uğur**, [cebrail.buzza.com.tr](https://cebrail.buzza.com.tr). Claude'un yardımıyla geliştirildi.

[MIT lisansı](LICENSE) ile paylaşılmıştır.

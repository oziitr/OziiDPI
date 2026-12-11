# OziiDPI 1.2.0

Yapımcı: ozii

## Yerleşik DPI motoru

- DPI aşma artık harici SpoofDPI programı olmadan `ozii-cli.exe` içinde yapılır.
  Yönetici izni veya sürücü gerekmez.
- **ISS DNS'i atlanır:** Adlar Yandex `77.88.8.8:1253`, AdGuard/OpenDNS `5353`/`443`
  gibi alternatif portlardan, olmazsa TCP üzerinden 1.1.1.1 / 8.8.8.8 / 9.9.9.9 ile
  çözülür. Engel sayfası ve özel IP yanıtları atılır.
- **Stratejiler:** `tlsrec-split` (ClientHello SNI ortasından iki TLS kaydına bölünür),
  `sni-split`, `tlsrec-disorder`, `disorder` (ilk parça TTL=1), `tlsrec-multi`, `plain`.
- **Otomatik seçim:** Sunucu yanıt vermezse (RST/zaman aşımı) sonraki strateji denenir.
  Çalışan strateji `%LOCALAPPDATA%\OziiDPI\strategy.txt` dosyasına kaydedilir.

## Düzeltmeler

- Discord 1.0.92xx'te görülen `Cannot find module 'discord_desktop_core'` hatası
  giderildi: Discord'a aynı sürümün modül klasörü `localModulesRoot` ile gösterilir.
- Discord ayar dosyası artık 2 yerine 20 saniye sonra geri yüklenir (yavaş diskler).
- Bağlantıların rastgele düşmesine yol açan Windows non-blocking soket hatası giderildi.
- `ozii-cli stop` komutunun bazen yok sayılması düzeltildi.
- 39572 portu doluysa backend sessizce başka porta geçmek yerine anlaşılır hata verir.
- Discord alan adı listesi genişletildi.

## Bilinen sınırlar

- Kurulum dosyası imzasızdır; Windows 11 Akıllı Uygulama Denetimi açıksa engellenir.
- Discord sesli görüşmesi (UDP) tünelden geçmez.

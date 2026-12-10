use alloc::format;
use alloc::vec::Vec;
use bincode::de::read::Reader;
use bincode::enc::write::Writer;
use bincode::error::DecodeError;
use bincode::error::EncodeError;
use core::convert::Infallible;
use core::marker::PhantomData;
use esp_hal::time::{Duration, Instant};
use esp_hal::uart::{self, Uart};
use esp_hal::usb::usb_serial_jtag::UsbSerialJtag;
use esp_hal::Blocking;
use frostsnap_comms::Direction;
use frostsnap_comms::MagicBytes;
use frostsnap_comms::ReceiveSerial;
use frostsnap_comms::BINCODE_CONFIG;
use frostsnap_comms::RESET_SIGNAL_BYTE;

use crate::uart_interrupt::{UartHandle, UartNum, UartReceiver};

pub struct SerialInterface<'a, D> {
    io: SerialIo<'a>,
    magic_bytes_progress: usize,
    direction: PhantomData<D>,
}

impl<'a, D> SerialInterface<'a, D> {
    pub fn new_uart(uart: Uart<'static, Blocking>, uart_num: UartNum) -> Self {
        // Register UART for interrupt handling
        let (handle, consumer) = crate::uart_interrupt::register_uart(uart, uart_num);

        Self {
            io: SerialIo::Uart {
                handle,
                uart_num,
                consumer,
            },
            magic_bytes_progress: 0,
            direction: PhantomData,
        }
    }

    pub fn is_jtag(&self) -> bool {
        matches!(self.io, SerialIo::Jtag { .. })
    }
}

impl<'a, D> SerialInterface<'a, D> {
    pub fn new_jtag(jtag: UsbSerialJtag<'a, Blocking>) -> Self {
        Self {
            io: SerialIo::Jtag {
                jtag,
                peek_byte: None,
            },
            magic_bytes_progress: 0,
            direction: PhantomData,
        }
    }
}

impl<'a, D> SerialInterface<'a, D>
where
    D: Direction,
{
    pub fn fill_buffer(&mut self) {
        // Let the SerialIo implementation handle filling its queue
        self.io.fill_queue();
    }

    pub fn find_and_remove_magic_bytes(&mut self) -> bool {
        self.fill_buffer();
        // Check if there's any data available
        if !self.io.has_data() {
            return false;
        }
        let magic_bytes_progress = self.magic_bytes_progress;
        let (progress, found) = frostsnap_comms::make_progress_on_magic_bytes::<D>(
            core::iter::from_fn(|| self.io.read_byte()),
            magic_bytes_progress,
        );
        self.magic_bytes_progress = progress;
        found.is_some()
    }

    pub fn send(
        &mut self,
        message: <D::Opposite as Direction>::RecvType,
    ) -> Result<(), bincode::error::EncodeError> {
        bincode::encode_into_writer(
            ReceiveSerial::<D::Opposite>::Message(message),
            &mut *self,
            BINCODE_CONFIG,
        )?;
        self.io.nb_flush();
        Ok(())
    }

    /// The bytes [`send`](Self::send) writes for `message`, for a caller that writes them itself.
    pub fn message_frame(message: <D::Opposite as Direction>::RecvType) -> Vec<u8> {
        bincode::encode_to_vec(
            ReceiveSerial::<D::Opposite>::Message(message),
            BINCODE_CONFIG,
        )
        .expect("a message always encodes")
    }

    /// Writes as much of `bytes` as the peer takes before `deadline`, and returns how many that
    /// was. On USB it never waits past the deadline on a host that has stopped reading. On UART
    /// each byte waits for a FIFO slot, which the line frees at the baud rate whether or not
    /// anyone listens, so there the baud rate bounds it instead.
    pub fn write_before(&mut self, bytes: &[u8], deadline: Instant) -> usize {
        let mut written = 0;
        for &byte in bytes {
            while self.io.write_byte_nb(byte).is_err() {
                if Instant::now() >= deadline {
                    self.io.nb_flush();
                    return written;
                }
            }
            written += 1;
        }
        self.io.nb_flush();
        written
    }

    /// Writes `bytes` and waits for them to leave, however long the peer takes, calling `waiting`
    /// each time it has to wait.
    pub fn write_all_waiting(&mut self, bytes: &[u8], mut waiting: impl FnMut()) {
        for &byte in bytes {
            while self.io.write_byte_nb(byte).is_err() {
                waiting();
            }
        }
        while !self.io.poll_flush() {
            waiting();
        }
    }

    pub fn receive(&mut self) -> Option<Result<ReceiveSerial<D>, bincode::error::DecodeError>>
    where
        ReceiveSerial<D>: bincode::Decode<()>,
    {
        self.fill_buffer();
        if self.io.has_data() {
            Some(bincode::decode_from_reader(self, BINCODE_CONFIG))
        } else {
            None
        }
    }

    pub fn write_magic_bytes(&mut self) -> Result<(), bincode::error::EncodeError> {
        bincode::encode_into_writer(
            ReceiveSerial::<D::Opposite>::MagicBytes(MagicBytes::default()),
            &mut *self,
            BINCODE_CONFIG,
        )?;
        self.io.nb_flush();
        Ok(())
    }
    pub fn write_conch(&mut self) -> Result<(), bincode::error::EncodeError> {
        bincode::encode_into_writer(
            ReceiveSerial::<D::Opposite>::Conch,
            &mut *self,
            BINCODE_CONFIG,
        )?;
        self.io.nb_flush();

        Ok(())
    }

    pub fn send_reset_signal(&mut self) -> Result<(), bincode::error::EncodeError> {
        bincode::encode_into_writer(
            ReceiveSerial::<D::Opposite>::Reset,
            &mut *self,
            BINCODE_CONFIG,
        )?;
        self.flush();

        Ok(())
    }

    /// Like [`Self::send_reset_signal`], but calls `waiting` each time it has to wait on the peer,
    /// for a caller with something to do meanwhile.
    pub fn send_reset_signal_waiting(&mut self, waiting: impl FnMut()) {
        self.write_all_waiting(&[RESET_SIGNAL_BYTE], waiting);
    }

    /// Like [`Self::send_reset_signal_nb`], for right before a hardware reset. On UART it also waits
    /// for the byte to leave the line, so the reset can't cut it off. That takes no reader, only the
    /// baud rate. On USB it still never waits.
    pub fn send_reset_signal_before_reset(&mut self) {
        let _ = self.io.write_byte_nb(RESET_SIGNAL_BYTE);
        self.io.poll_flush();
    }

    /// Best effort, unlike [`Self::send_reset_signal`]: one byte that never waits for the other side
    /// to read it. On USB it is dropped if the TX FIFO is full; on UART it waits for one FIFO slot,
    /// which the line frees at the baud rate.
    pub fn send_reset_signal_nb(&mut self) {
        let _ = self.io.write_byte_nb(RESET_SIGNAL_BYTE);
        self.io.nb_flush();
    }

    /// Blocking flush
    pub fn flush(&mut self) {
        self.io.flush()
    }

    pub fn inner_mut(&mut self) -> &mut SerialIo<'a> {
        &mut self.io
    }

    /// Try to read a byte without blocking
    pub fn read_byte(&mut self) -> nb::Result<u8, core::convert::Infallible> {
        // Then try to read
        if let Some(byte) = self.io.read_byte() {
            Ok(byte)
        } else {
            Err(nb::Error::WouldBlock)
        }
    }
}

impl<D> Reader for SerialInterface<'_, D>
where
    D: Direction,
{
    fn read(&mut self, bytes: &mut [u8]) -> Result<(), DecodeError> {
        for (i, target_byte) in bytes.iter_mut().enumerate() {
            let start_time = Instant::now();
            *target_byte = loop {
                if let Some(next_byte) = self.io.read_byte() {
                    break next_byte;
                }

                self.fill_buffer();

                if start_time.elapsed() > Duration::from_millis(1_000) {
                    return Err(DecodeError::UnexpectedEnd {
                        additional: bytes.len() - i + 1,
                    });
                }
            };
        }
        Ok(())
    }
}

impl<D> Writer for SerialInterface<'_, D> {
    fn write(&mut self, bytes: &[u8]) -> Result<(), EncodeError> {
        match self.io.write_bytes(bytes) {
            Err(e) => Err(EncodeError::OtherString(format!("{e:?}"))),
            Ok(()) => Ok(()),
        }
    }
}

pub enum SerialIo<'a> {
    Uart {
        handle: UartHandle,
        uart_num: UartNum,
        consumer: UartReceiver,
    },
    Jtag {
        jtag: UsbSerialJtag<'a, Blocking>,
        peek_byte: Option<u8>,
    },
}

impl SerialIo<'_> {
    /// Check if data is available without consuming it
    pub fn has_data(&self) -> bool {
        match self {
            SerialIo::Uart { consumer, .. } => consumer.peek().is_some(),
            SerialIo::Jtag { peek_byte, .. } => peek_byte.is_some(),
        }
    }

    /// Internal method to read a byte from the appropriate source
    pub fn read_byte(&mut self) -> Option<u8> {
        match self {
            SerialIo::Uart {
                consumer, handle, ..
            } => match consumer.dequeue() {
                Some(byte) => Some(byte),
                None => {
                    handle.fill_buffer();
                    consumer.dequeue()
                }
            },
            SerialIo::Jtag { jtag, peek_byte } => {
                // First check if we have a peeked byte
                if let Some(byte) = peek_byte.take() {
                    Some(byte)
                } else {
                    // Otherwise try to read directly
                    jtag.read_byte().ok()
                }
            }
        }
    }

    pub fn change_baud(&mut self, baudrate: u32) {
        self.flush();
        match self {
            SerialIo::Uart { handle, .. } => {
                handle.change_baud(baudrate);
            }
            SerialIo::Jtag { .. } => { /* no baud rate for USB jtag */ }
        }
    }
    pub fn fill_queue(&mut self) {
        match self {
            SerialIo::Uart { handle, .. } => {
                // Fill buffer with any bytes that haven't triggered an interrupt (< threshold)
                handle.fill_buffer();
            }
            SerialIo::Jtag { jtag, peek_byte } => {
                // For JTAG, fill the peek byte if empty
                if peek_byte.is_none() {
                    *peek_byte = jtag.read_byte().ok();
                }
            }
        }
    }

    pub fn write_byte_nb(&mut self, byte: u8) -> nb::Result<(), Infallible> {
        match self {
            SerialIo::Jtag { jtag, .. } => jtag.write_byte_nb(byte),
            SerialIo::Uart { handle, .. } => {
                // write_bytes is blocking, so we need to check if there's space first
                // For now, use write_bytes and convert the error
                match handle.write_bytes(&[byte]) {
                    Ok(_) => Ok(()),
                    Err(_) => Err(nb::Error::WouldBlock), // Assume any error is WouldBlock
                }
            }
        }
    }

    pub fn write_bytes(&mut self, bytes: &[u8]) -> Result<(), SerialInterfaceError> {
        match self {
            SerialIo::Uart { handle, .. } => handle
                .write_bytes(bytes)
                .map_err(SerialInterfaceError::UartWriteError)?,
            SerialIo::Jtag { jtag, .. } => {
                let _infallible = jtag.write(bytes);
            }
        }
        Ok(())
    }

    pub fn nb_flush(&mut self) {
        match self {
            SerialIo::Uart { .. } => {
                // there is no reason to call this on uart. It will just block until data is
                // actually written.
            }
            SerialIo::Jtag { jtag, .. } => {
                // JTAG actually does need to get flushed sometimes. We don't need to block on it
                // though so ignore return value.
                let _ = jtag.flush_tx_nb();
            }
        }
    }

    /// One step of [`flush`](Self::flush): whether everything written has left. On UART that
    /// takes no peer, only the baud rate, so it finishes here.
    pub fn poll_flush(&mut self) -> bool {
        match self {
            SerialIo::Uart { handle, .. } => {
                handle.flush_tx();
                true
            }
            SerialIo::Jtag { jtag, .. } => jtag.flush_tx_nb().is_ok(),
        }
    }

    // Blocking flush. The only time to use this is to make sure everything has been written before
    // moving onto something else. Usually you don't want this but it's necessary to do if you write
    // something before resetting.
    pub fn flush(&mut self) {
        match self {
            SerialIo::Uart { handle, .. } => handle.flush_tx(),
            SerialIo::Jtag { jtag, .. } => {
                // flushes and waits until everything has been written
                let _ = jtag.flush_tx();
            }
        }
    }
}

#[derive(Debug)]
pub enum SerialInterfaceError {
    UartReadError,
    UartWriteError(uart::TxError),
    JtagError,
}

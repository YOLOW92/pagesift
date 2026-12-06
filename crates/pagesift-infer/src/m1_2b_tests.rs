use crate::{
    Activation, RawTensor, Tensor, backend::Backend, effective_cpu_fanout,
    estimate_f32_tensor_bytes, max_cpu_fanout, ops, scoped_with_budget,
};

struct MagicNineBackend;

impl Backend for MagicNineBackend {
    fn matmul(&self, a: &Tensor, b: &Tensor, _: bool) -> Option<Vec<f32>> {
        Some(vec![9.0; a.shape[0] * b.shape[1]])
    }

    fn conv2d(
        &self,
        _: &Tensor,
        _: &Tensor,
        _: Option<&[f32]>,
        _: (usize, usize),
        _: (usize, usize),
        _: (usize, usize),
        _: usize,
    ) -> Option<Vec<f32>> {
        None
    }

    fn activate(&self, _: &mut [f32], _: Activation) -> bool {
        false
    }
}

#[test]
fn cpu_fanout_and_tensor_byte_estimates_behave_correctly() {
    let max_fanout = max_cpu_fanout();
    assert!(max_fanout >= 1);
    assert_eq!(effective_cpu_fanout(0), 1);
    assert_eq!(effective_cpu_fanout(1), 1);
    assert_eq!(effective_cpu_fanout(usize::MAX), max_fanout);

    assert_eq!(estimate_f32_tensor_bytes(&[2, 3, 4]), Some(96));
    assert_eq!(estimate_f32_tensor_bytes(&[]), Some(4));
    assert_eq!(estimate_f32_tensor_bytes(&[usize::MAX, 2]), None);
    let _raw_unused: Option<RawTensor> = None;
}

#[test]
fn scoped_with_budget_skips_backend_when_gpu_vram_cap_is_zero() {
    let a = Tensor::new(vec![2, 2], vec![1.0, 2.0, 3.0, 4.0]);
    let b = Tensor::new(vec![2, 2], vec![1.0, 0.0, 0.0, 1.0]);

    let cpu_out = scoped_with_budget(0, &MagicNineBackend, || ops::matmul(&a, &b));
    assert_eq!(cpu_out.data, vec![1.0, 2.0, 3.0, 4.0]);

    let gpu_out = scoped_with_budget(1 << 20, &MagicNineBackend, || ops::matmul(&a, &b));
    assert_eq!(gpu_out.data, vec![9.0, 9.0, 9.0, 9.0]);
}

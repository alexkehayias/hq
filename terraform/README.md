# Terraform

Infrastructure for `hq`, managed with [OpenTofu](https://opentofu.org/) (`tofu`).

## What's here

- `s3.tf` — a private, versioned, SSE-S3-encrypted S3 bucket with a bucket
  policy that denies non-TLS requests and a lifecycle rule that aborts stale
  multipart uploads.
- `iam.tf` — an IAM user with an inline policy allowing only read/write access
  to that bucket, plus an access key for programmatic use.
- `outputs.tf` — bucket identifiers and the access key (secret is marked
  sensitive).

## Usage

The AWS provider uses credentials from your environment; none are configured
in HCL.

`aws_region` and `bucket_name` are required variables with no defaults — pass
them on the command line (`bucket_name` must be globally unique):

```bash
cd terraform
tofu init
tofu plan \
  -var "aws_region=us-west-2" \
  -var "bucket_name=hq-backups"
tofu apply \
  -var "aws_region=us-west-2" \
  -var "bucket_name=hq-backups"
```

`destroy` needs the same arguments:

```bash
tofu destroy \
  -var "aws_region=us-west-2" \
  -var "bucket_name=hq-backups"
```

Read the generated credentials:

```bash
tofu output access_key_id
tofu output -raw secret_access_key
```

## Notes

- State is local by default and contains the IAM secret access key. Never
  commit `*.tfstate*` (already ignored). Move to an encrypted remote backend
  once one exists.
- `*.tfvars` files are gitignored in case you later prefer a var file.
- The bucket has no `force_destroy`, so `tofu destroy` fails while it still
  contains objects or versions.
